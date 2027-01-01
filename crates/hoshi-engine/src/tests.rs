use super::*;
use crate::thread_tools::Modes;
use hoshi_core::{
    AccessMode, ApprovalDecision, BackgroundTask, Effort, GitAction, GitActionRequest,
    ProviderCopy, RequestResponse, RequestStatus, ThreadStatus, ToolDetail,
};
use hoshi_providers::OutputSink;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{self, Receiver, Sender};

mod keep_awake;
mod provider_upkeep;
mod sign_ins;

#[derive(Debug, Clone, PartialEq)]
struct Request {
    cwd: String,
    prompt: String,
    resume: Option<String>,
    resume_at: Option<String>,
    model: Option<String>,
    attachments: Vec<TurnAttachment>,
    instructions: Option<String>,
    subagent_effort: SubagentEffort,
}

/// Records each request and replays a script; a turn whose script does not
/// end it waits for an interrupt.
struct FakeAdapter {
    requests: Mutex<Vec<Request>>,
    script: Vec<ProviderOutput>,
    /// What a title request answers; `None` declines.
    title: Option<String>,
    /// What the user answered the turns' requests, by request id.
    responses: Arc<Mutex<Vec<(String, RequestResponse)>>>,
    /// Messages that joined a running turn, by id; `None` refuses them all.
    steers: Option<Arc<Mutex<Vec<String>>>>,
    /// Ends each waiting turn, in the order they started.
    finishers: Mutex<Vec<Sender<TurnOutcome>>>,
}

struct FakeTurn {
    stop: Sender<TurnOutcome>,
    responses: Arc<Mutex<Vec<(String, RequestResponse)>>>,
    steers: Option<Arc<Mutex<Vec<String>>>>,
}

impl RunningTurn for FakeTurn {
    fn interrupt(&self) {
        let _ = self.stop.send(TurnOutcome::Interrupted);
    }

    fn stop_background_task(&self, _task_id: &str) {
        let _ = self.stop.send(TurnOutcome::Completed);
    }

    fn steer(
        &self,
        message_id: &str,
        _prompt: &str,
        _attachments: &[TurnAttachment],
        _at_once: bool,
    ) -> bool {
        let Some(steers) = &self.steers else {
            return false;
        };
        steers.lock().unwrap().push(message_id.to_owned());
        true
    }

    fn respond(&self, request_id: &str, response: &RequestResponse) {
        self.responses
            .lock()
            .unwrap()
            .push((request_id.to_owned(), response.clone()));
    }
}

impl ProviderAdapter for FakeAdapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn generate_title(&self, _request: &TitleRequest) -> Option<hoshi_providers::GeneratedTitle> {
        Some(hoshi_providers::GeneratedTitle {
            title: self.title.clone()?,
            needs_refinement: false,
        })
    }

    fn compacts_idle_threads(&self) -> bool {
        true
    }

    fn subagent_resumption(&self, resume_id: &str) -> Option<String> {
        Some(format!("resume it as {resume_id}"))
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        mut sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        let mut requests = self.requests.lock().unwrap();
        let turn = requests.len();
        requests.push(Request {
            cwd: request.cwd,
            prompt: request.prompt,
            resume: request.resume_session_id,
            resume_at: request.resume_session_at,
            model: request.model,
            attachments: request.attachments,
            instructions: request.instructions,
            subagent_effort: request.subagent_effort,
        });
        let script: Vec<_> = self
            .script
            .iter()
            .cloned()
            .map(|output| match output {
                ProviderOutput::AssistantMessage { item_id, text } => {
                    let item_id = format!("{turn}:{item_id}");
                    ProviderOutput::AssistantMessage { item_id, text }
                }
                other => other,
            })
            .collect();
        let (stop, stopped) = mpsc::channel();
        self.finishers.lock().unwrap().push(stop.clone());
        thread::spawn(move || {
            let ends = script
                .iter()
                .any(|output| matches!(output, ProviderOutput::TurnCompleted { .. }));
            script.into_iter().for_each(&mut sink);
            if !ends {
                let outcome = stopped.recv().unwrap_or(TurnOutcome::Interrupted);
                sink(ProviderOutput::TurnCompleted { outcome });
            }
        });
        Ok(Box::new(FakeTurn {
            stop,
            responses: self.responses.clone(),
            steers: self.steers.clone(),
        }))
    }
}

struct Harness {
    engine: Engine,
    adapter: Arc<FakeAdapter>,
    events: Receiver<Event>,
    startups: Receiver<hoshi_core::ThreadStartup>,
    /// The background commands the app was told of.
    backgrounds: Receiver<ThreadBackgroundTasks>,
    /// What the composers were told to offer, or to stop offering.
    suggestions: Receiver<ThreadPromptSuggestion>,
    root: String,
    data_dir: PathBuf,
}

struct LimitsAdapter {
    asks: Mutex<u8>,
}

impl ProviderAdapter for LimitsAdapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        thread::sleep(Duration::from_millis(50));
        let mut asks = self.asks.lock().unwrap();
        *asks += 1;
        Some(UsageLimits {
            windows: vec![hoshi_core::UsageWindow {
                kind: hoshi_core::UsageWindowKind::Session,
                model: None,
                used_percent: *asks,
                window_minutes: 300,
                resets_at: None,
            }],
            banked_resets: None,
            account: None,
            extra_usage: None,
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

/// Banks one reset of `grant_a` and answers each spend with the next of `answers`.
struct ResetAdapter {
    answers: Mutex<Vec<BankedResetSpend>>,
    spends: Mutex<Vec<(String, String)>>,
}

impl ProviderAdapter for ResetAdapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        Some(UsageLimits {
            windows: Vec::new(),
            banked_resets: Some(hoshi_core::BankedResets {
                count: 2,
                next_grant_id: Some("grant_a".into()),
                expires_at: Vec::new(),
                grants: ["grant_a", "grant_b"]
                    .map(|id| hoshi_core::BankedGrant {
                        id: id.into(),
                        kind: hoshi_core::ResetKind::Session,
                        resets: 1,
                        expires_at: None,
                    })
                    .into(),
            }),
            account: None,
            extra_usage: None,
        })
    }

    fn spend_banked_reset(&self, grant_id: &str, request_id: &str) -> BankedResetSpend {
        self.spends
            .lock()
            .unwrap()
            .push((grant_id.to_owned(), request_id.to_owned()));
        self.answers.lock().unwrap().remove(0)
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

/// Reports 1.0.0 against a 1.1.0 release until its updater ran, or nothing installed when
/// `missing`. Its update writes `marker`, which the installed version reads.
struct OutdatedAdapter {
    marker: PathBuf,
    missing: bool,
}

impl ProviderAdapter for OutdatedAdapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn account_status(&self) -> ProviderAccountStatus {
        if self.marker.is_file() || !self.missing {
            ProviderAccountStatus::Ready
        } else {
            ProviderAccountStatus::NotInstalled
        }
    }

    fn installation(&self) -> Option<Installation> {
        let updated = self.marker.is_file();
        let marker = self.marker.display();
        let (program, args) = if cfg!(windows) {
            (
                "cmd",
                vec!["/C".to_owned(), format!("echo updated> {marker}")],
            )
        } else {
            (
                "sh",
                vec!["-c".to_owned(), format!("echo updated > '{marker}'")],
            )
        };
        let installed = match (updated, self.missing) {
            (true, _) => Some("1.1.0".into()),
            (false, true) => None,
            (false, false) => Some("1.0.0".into()),
        };
        Some(Installation {
            installed,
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
fn an_outdated_cli_is_updated_and_checked_again() {
    let (sender, versions) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::ProviderVersion(ProviderVersionUpdate {
            version: Some(version),
            ..
        }) = notification
        {
            let _ = sender.send(version);
        }
    });
    let dir = scratch_dir("provider-update");
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapter(Some(Arc::new(OutdatedAdapter {
        marker: dir.join("updated"),
        missing: false,
    })));

    let checked = checked_version(&engine);
    assert!(checked.update_available);
    assert!(checked.update_command.is_some());

    engine.update_provider();
    let finished = versions
        .iter()
        .find(|version| {
            !matches!(
                version.update,
                ProviderUpdate::Idle | ProviderUpdate::Running { .. }
            )
        })
        .unwrap();

    assert_eq!(finished.update, ProviderUpdate::Succeeded);
    assert_eq!(finished.installed.as_deref(), Some("1.1.0"));
    assert!(!finished.update_available);
}

/// hoshi's own copy of an up-to-date CLI, leaving a file named after what was done to it.
struct CopyAdapter {
    dir: PathBuf,
    provider: &'static str,
    /// How many times its installation was looked up.
    lookups: AtomicUsize,
}

impl CopyAdapter {
    fn new(dir: &Path, provider: &'static str) -> Self {
        Self {
            dir: dir.to_path_buf(),
            provider,
            lookups: AtomicUsize::new(0),
        }
    }
}

impl ProviderAdapter for CopyAdapter {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels {
            provider: self.provider.into(),
            ..hoshi_core::ProviderModels::default()
        }
    }

    fn account_status(&self) -> ProviderAccountStatus {
        if self.dir.join("removed").is_file() {
            ProviderAccountStatus::NotInstalled
        } else {
            ProviderAccountStatus::Ready
        }
    }

    fn installation(&self) -> Option<Installation> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let removed = self.dir.join("removed").is_file();
        let marker = self.dir.join("reinstalled");
        let marker = marker.display();
        let (program, args) = if cfg!(windows) {
            ("cmd", vec!["/C".to_owned(), format!("echo done> {marker}")])
        } else {
            (
                "sh",
                vec!["-c".to_owned(), format!("echo done > '{marker}'")],
            )
        };
        Some(Installation {
            installed: (!removed).then(|| "1.1.0".into()),
            latest: Some("1.1.0".into()),
            updater: Some(Updater::Command {
                env: Vec::new(),
                program: program.into(),
                args,
            }),
            copy: (!removed).then_some(ProviderCopy::Hoshi),
        })
    }

    fn remove_installation(&self) -> Result<(), hoshi_providers::UpdateFailure> {
        std::fs::write(self.dir.join("removed"), "").unwrap();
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

#[test]
fn hoshis_copy_is_installed_again_or_removed_on_request() {
    let (notify, updates) = version_updates();
    let dir = scratch_dir("provider-copy");
    std::fs::create_dir_all(&dir).unwrap();
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    let copy = Arc::new(CopyAdapter::new(&dir, DEFAULT_PROVIDER));
    engine.set_adapter(Some(copy.clone()));
    let ended = || {
        updates
            .iter()
            .filter_map(|update| update.version)
            .find(|version| !matches!(version.update, ProviderUpdate::Running { .. }))
            .unwrap()
    };
    let checked = checked_version(&engine);
    assert_eq!(checked.copy, Some(ProviderCopy::Hoshi));
    assert!(!checked.update_available);

    updates.try_iter().for_each(drop);
    engine.reinstall_provider_of(DEFAULT_PROVIDER);
    assert_eq!(ended().update, ProviderUpdate::Succeeded);
    assert!(
        dir.join("reinstalled").is_file(),
        "it ran though up to date"
    );

    updates.try_iter().for_each(drop);
    copy.lookups.store(0, Ordering::SeqCst);
    engine.remove_provider_copy_of(DEFAULT_PROVIDER);
    let removed = ended();
    assert_eq!(removed.update, ProviderUpdate::Idle);
    assert_eq!((removed.installed, removed.copy), (None, None));
    assert_eq!(
        copy.lookups.load(Ordering::SeqCst),
        1,
        "removing looks up no release before"
    );
    wait_until(|| {
        engine.providers_status().accounts.get(DEFAULT_PROVIDER)
            == Some(&ProviderAccountStatus::NotInstalled)
    });
}

/// Runs `work` on an engine whose update waits for a check to end.
fn while_update_waits(
    name: &str,
    work: impl FnOnce(&Engine),
) -> (Engine, Receiver<ProviderVersionUpdate>, PathBuf) {
    let (notify, updates) = version_updates();
    let dir = scratch_dir(name);
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapter(Some(Arc::new(OutdatedAdapter {
        marker: dir.join("updated"),
        missing: false,
    })));
    wait_for_versions(&updates, &[DEFAULT_PROVIDER]);
    let maintenance = engine.maintenance.clone();
    let checking = maintenance.lock().unwrap();
    engine.update_provider();
    work(&engine);
    drop(checking);
    (engine, updates, dir)
}

/// The CLI as checked, by this ask or by the check `set_adapter` starts, which this ask
/// skips while it runs.
fn checked_version(engine: &Engine) -> ProviderVersion {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(version) = engine.check_provider_version() {
            return version;
        }
        assert!(Instant::now() < deadline, "the CLI was never checked");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_until_updated(engine: &Engine) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !lock(&engine.state).updating.is_empty() {
        assert!(Instant::now() < deadline, "the update never ended");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn asking_twice_while_a_check_runs_updates_once_and_keeps_how_it_ended() {
    let (engine, _updates, _) = while_update_waits("update-twice", |engine| {
        let version = engine.provider_version().unwrap();
        assert!(matches!(version.update, ProviderUpdate::Running { .. }));
        engine.update_provider();
    });

    wait_until_updated(&engine);
    thread::sleep(Duration::from_millis(100));
    let version = engine.provider_version().unwrap();
    assert_eq!(version.update, ProviderUpdate::Succeeded);
}

#[test]
fn a_provider_disabled_mid_update_stays_forgotten() {
    let (engine, _updates, _) =
        while_update_waits("update-disabled", |engine| engine.set_adapter(None));

    wait_until_updated(&engine);
    assert_eq!(engine.provider_version(), None);
}

#[test]
fn a_turn_waits_for_its_provider_s_update() {
    let harness = Harness::in_memory("update-parks", completed_turn());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    assert!(lock(&harness.engine.state).begin_update(DEFAULT_PROVIDER));
    harness.send("t", "m1", "hello");
    assert!(adapter.requests.lock().unwrap().is_empty());

    update_provider(
        &harness.engine.state,
        &harness.engine.maintenance,
        DEFAULT_PROVIDER,
    );

    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_missing_cli_is_installed_and_its_account_checked_again() {
    let (sender, notifications) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Providers(status) = notification {
            let _ = sender.send(status);
        }
    });
    let dir = scratch_dir("provider-install");
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapter(Some(Arc::new(OutdatedAdapter {
        marker: dir.join("updated"),
        missing: true,
    })));
    let checked = checked_version(&engine);
    assert_eq!(checked.installed, None);
    assert!(!checked.update_available);

    engine.update_provider();
    let mut revisions = Vec::new();
    let status = loop {
        let status = notifications.recv_timeout(Duration::from_secs(30)).unwrap();
        revisions.push(status.revision);
        if status.accounts.contains_key(DEFAULT_PROVIDER) {
            break status;
        }
    };
    assert!(
        revisions.len() > 1,
        "the update's progress sends the status too"
    );
    assert!(revisions.is_sorted_by(|a, b| a < b), "{revisions:?}");

    let version = &status.versions[DEFAULT_PROVIDER];
    assert_eq!(version.update, ProviderUpdate::Succeeded);
    assert_eq!(version.installed.as_deref(), Some("1.1.0"));
    assert_eq!(
        status.accounts.get(DEFAULT_PROVIDER),
        Some(&ProviderAccountStatus::Ready)
    );
}

/// Reports `version` as installed, with no release to compare it with.
struct InstalledAdapter {
    provider: &'static str,
    version: &'static str,
    account: ProviderAccountStatus,
}

impl ProviderAdapter for InstalledAdapter {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn installation(&self) -> Option<Installation> {
        Some(Installation {
            installed: Some(self.version.into()),
            latest: None,
            updater: None,
            copy: None,
        })
    }

    fn account_status(&self) -> ProviderAccountStatus {
        self.account
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

fn installed(
    provider: &'static str,
    version: &'static str,
    account: ProviderAccountStatus,
) -> Arc<dyn ProviderAdapter> {
    Arc::new(InstalledAdapter {
        provider,
        version,
        account,
    })
}

fn version_updates() -> (Notify, Receiver<ProviderVersionUpdate>) {
    let (sender, updates) = mpsc::channel();
    let sender = Mutex::new(sender);
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::ProviderVersion(update) = notification {
            let _ = sender.lock().unwrap().send(update);
        }
    });
    (notify, updates)
}

/// Waits for each of `providers` to report a version.
fn wait_for_versions(updates: &Receiver<ProviderVersionUpdate>, providers: &[&str]) {
    let mut waiting: HashSet<&str> = providers.iter().copied().collect();
    while !waiting.is_empty() {
        let update = updates.recv_timeout(Duration::from_secs(10)).unwrap();
        if update.version.is_some() {
            waiting.remove(update.provider.as_str());
        }
    }
}

#[test]
fn each_enabled_provider_keeps_its_own_version_and_account() {
    let (notify, updates) = version_updates();
    let dir = scratch_dir("provider-versions");
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapters(vec![
        installed(DEFAULT_PROVIDER, "2.1.325", ProviderAccountStatus::Ready),
        installed("copilot", "1.0.112", ProviderAccountStatus::NotInstalled),
    ]);
    wait_for_versions(&updates, &[DEFAULT_PROVIDER, "copilot"]);

    let status = engine.check_providers();

    let installed_of = |provider: &str| status.versions[provider].installed.clone();
    assert_eq!(installed_of(DEFAULT_PROVIDER).as_deref(), Some("2.1.325"));
    assert_eq!(installed_of("copilot").as_deref(), Some("1.0.112"));
    assert_eq!(
        status.accounts["copilot"],
        ProviderAccountStatus::NotInstalled
    );
    assert_eq!(
        status.accounts[DEFAULT_PROVIDER],
        ProviderAccountStatus::Ready
    );
    assert!(status.checked_at.is_some());
    assert_eq!(
        engine.provider_version().unwrap().installed.as_deref(),
        Some("2.1.325")
    );
    let again = engine.providers_status();
    assert!(again.revision > status.revision);
    assert_eq!(
        ProvidersStatus {
            revision: status.revision,
            ..again
        },
        status
    );
}

#[test]
fn a_disabled_provider_forgets_its_version_and_says_so() {
    let (notify, updates) = version_updates();
    let dir = scratch_dir("provider-disabled");
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapters(vec![
        installed(DEFAULT_PROVIDER, "2.1.325", ProviderAccountStatus::Ready),
        installed("copilot", "1.0.112", ProviderAccountStatus::Ready),
    ]);
    wait_for_versions(&updates, &[DEFAULT_PROVIDER, "copilot"]);
    engine.check_providers();

    engine.set_adapters(vec![installed(
        DEFAULT_PROVIDER,
        "2.1.325",
        ProviderAccountStatus::Ready,
    )]);

    let forgotten = updates
        .iter()
        .find(|update| update.version.is_none())
        .unwrap();
    assert_eq!(forgotten.provider, "copilot");
    let status = engine.providers_status();
    assert!(!status.versions.contains_key("copilot"));
    assert!(!status.accounts.contains_key("copilot"));
    assert!(status.versions.contains_key(DEFAULT_PROVIDER));
}

#[test]
fn usage_limits_are_read_once_while_fresh_and_kept_across_restarts() {
    let data_dir = scratch_dir("usage-limits");
    let notify: Notify = Arc::new(|_| {});
    let engine = Engine::open(&data_dir, notify.clone()).unwrap();
    let adapter = Arc::new(LimitsAdapter {
        asks: Mutex::new(0),
    });

    engine.set_adapter(Some(adapter.clone()));
    let first = engine.usage_limits(false).unwrap();
    assert_eq!(*adapter.asks.lock().unwrap(), 1);
    assert_eq!(engine.usage_limits(false), Some(first));

    let forced = engine.usage_limits(true).unwrap();
    assert_eq!(*adapter.asks.lock().unwrap(), 2);
    drop(engine);

    let restarted = Engine::open(&data_dir, notify).unwrap();
    assert_eq!(restarted.known_usage_limits(), Some(forced));
}

#[test]
fn settings_deletes_and_quitting_never_wait_for_a_busy_browser() {
    let engine = Engine::open(&scratch_dir("busy-browser"), Arc::new(|_| {})).unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t".into(),
            project_id: None,
            title: "chat".into(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::default_provider(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::default(),
            plan_mode: false,
        })
        .unwrap();
    let (held, busy) = mpsc::channel();
    let browsing = engine.browsing.clone();
    let slow_page = thread::spawn(move || {
        let _launching = browsing.hold_launch();
        held.send(()).unwrap();
        thread::sleep(Duration::from_secs(5));
    });
    busy.recv().unwrap();

    let started = Instant::now();
    engine.set_browser(BrowserSettings {
        agent_access: false,
        ..BrowserSettings::default()
    });
    engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    engine.close_browser();
    assert!(started.elapsed() < BROWSER_CLOSE_WAIT + Duration::from_secs(1));
    assert!(!hold(&engine.browser_settings).agent_access);
    slow_page.join().unwrap();
}

#[test]
fn an_unanswered_spend_is_retried_with_the_same_request() {
    let data_dir = scratch_dir("banked-resets");
    let engine = Engine::open(&data_dir, Arc::new(|_| {})).unwrap();
    let unconfirmed = BankedResetSpend::Failed {
        reason: BankedResetFailure::Unconfirmed,
    };
    let adapter = Arc::new(ResetAdapter {
        answers: Mutex::new(vec![
            unconfirmed,
            BankedResetSpend::Reset,
            BankedResetSpend::NothingToReset,
        ]),
        spends: Mutex::default(),
    });

    assert_eq!(engine.spend_banked_reset(), BankedResetSpend::NoneLeft);
    engine.set_adapter(Some(adapter.clone()));
    engine.usage_limits(true).unwrap();
    assert_eq!(engine.spend_banked_reset(), unconfirmed);
    assert_eq!(engine.spend_banked_reset(), BankedResetSpend::Reset);
    assert_eq!(
        engine.spend_banked_reset(),
        BankedResetSpend::NothingToReset
    );

    let spends = adapter.spends.lock().unwrap();
    assert!(spends.iter().all(|(grant, _)| grant == "grant_a"));
    assert_eq!(spends[0].1, spends[1].1);
    assert_ne!(spends[1].1, spends[2].1);
}

#[test]
fn a_turn_s_defaults_are_named_by_the_catalog() {
    let mut catalog = catalog_of(DEFAULT_PROVIDER, &["opus", "haiku"]);
    catalog.models[0].efforts = vec![Effort::Medium, Effort::High];
    catalog.models[0].default_effort = Some(Effort::Medium);
    let choice = |model: Option<&str>, effort| ModelChoice {
        provider: DEFAULT_PROVIDER.into(),
        model: model.map(str::to_owned),
        effort,
        fast_mode: false,
        ultracode: false,
    };
    let named_as = |mut choice: ModelChoice, recorded| {
        name_choice(&mut choice, &catalog, recorded);
        (choice.model, choice.effort)
    };
    let named = |choice| named_as(choice, false);
    assert_eq!(
        taken_effort(&catalog, Some("opus"), Some(Effort::Max)),
        Some(Effort::Medium),
        "a turn is sent the effort its history records"
    );
    assert_eq!(
        taken_effort(&catalog, None, Some(Effort::High)),
        Some(Effort::High)
    );
    assert_eq!(
        taken_effort(&catalog, Some("gone"), Some(Effort::Max)),
        Some(Effort::Max)
    );
    assert_eq!(taken_effort(&catalog, Some("opus"), None), None);

    assert_eq!(
        named(choice(None, None)),
        (Some("opus".into()), Some(Effort::Medium))
    );
    assert_eq!(
        named(choice(None, Some(Effort::High))),
        (Some("opus".into()), Some(Effort::High))
    );
    assert_eq!(
        named(choice(Some("opus"), Some(Effort::Max))),
        (Some("opus".into()), Some(Effort::Medium)),
        "an effort the model doesn't take is its default"
    );
    assert_eq!(
        named_as(choice(Some("opus"), Some(Effort::Max)), true),
        (Some("opus".into()), Some(Effort::Max)),
        "what a turn ran on stays as it was, though the model no longer takes it"
    );
    assert_eq!(
        named_as(choice(None, None), true),
        (Some("opus".into()), Some(Effort::Medium))
    );
    assert_eq!(
        named(choice(Some("haiku"), Some(Effort::High))),
        (Some("haiku".into()), None)
    );
    assert_eq!(
        named(choice(Some("gone"), Some(Effort::High))),
        (Some("gone".into()), Some(Effort::High)),
        "a model the catalog doesn't list stays as it was"
    );
}

#[test]
fn a_spend_draws_from_the_grant_the_user_picked_when_it_is_listed() {
    let data_dir = scratch_dir("banked-grant");
    let engine = Engine::open(&data_dir, Arc::new(|_| {})).unwrap();
    let adapter = Arc::new(ResetAdapter {
        answers: Mutex::new(vec![BankedResetSpend::Reset]),
        spends: Mutex::default(),
    });
    engine.set_adapter(Some(adapter.clone()));
    engine.usage_limits(true).unwrap();

    assert_eq!(
        engine.spend_banked_grant(DEFAULT_PROVIDER, Some("unknown")),
        BankedResetSpend::NoneLeft
    );
    assert_eq!(
        engine.spend_banked_grant(DEFAULT_PROVIDER, Some("grant_b")),
        BankedResetSpend::Reset
    );
    let spends = adapter.spends.lock().unwrap();
    assert_eq!(spends.len(), 1);
    assert_eq!(spends[0].0, "grant_b");
}

#[test]
fn secret_files_past_their_day_go_when_the_engine_starts() {
    let data_dir = scratch_dir("old-secrets");
    let secrets = data_dir.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let (old, fresh) = (secrets.join("old"), secrets.join("fresh"));
    std::fs::write(&old, "token-1").unwrap();
    std::fs::write(&fresh, "token-2").unwrap();
    let file = std::fs::File::options().write(true).open(&old).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(25 * 60 * 60))
        .unwrap();
    drop(file);

    let _engine = Engine::from_store(
        Store::open_in_memory().unwrap(),
        &data_dir,
        Arc::new(|_| {}),
    )
    .unwrap();

    assert!(!old.exists());
    assert!(fresh.exists());
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hoshi-engine-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

impl Harness {
    /// An engine with project `p` on `root` and a local thread `t`.
    fn new(name: &str, root: PathBuf, store: Store, script: Vec<ProviderOutput>) -> Self {
        let (sender, events) = mpsc::channel();
        let (startup, startups) = mpsc::channel();
        let (background, backgrounds) = mpsc::channel();
        let (suggestion, suggestions) = mpsc::channel();
        let notify: Notify = Arc::new(move |notification| match notification {
            Notification::Event(envelope) => {
                let _ = sender.send(envelope.event);
            }
            Notification::TurnStartup(update) => {
                let _ = startup.send(update);
            }
            Notification::BackgroundTasks(update) => {
                let _ = background.send(update);
            }
            Notification::PromptSuggestion(update) => {
                let _ = suggestion.send(update);
            }
            _ => {}
        });
        let data_dir = scratch_dir(&format!("{name}-data"));
        let engine = Engine::from_store(store, &data_dir, notify).unwrap();
        let adapter = Arc::new(FakeAdapter {
            requests: Mutex::new(Vec::new()),
            script,
            title: None,
            responses: Arc::default(),
            steers: None,
            finishers: Mutex::default(),
        });
        engine.set_adapter(Some(adapter.clone()));
        let root = dunce::canonicalize(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        engine
            .dispatch(Command::ProjectCreate {
                project_id: "p".into(),
                title: "Repo".into(),
                workspace_root: root.clone(),
            })
            .unwrap();
        let harness = Self {
            engine,
            adapter,
            events,
            startups,
            backgrounds,
            suggestions,
            root,
            data_dir,
        };
        harness.create_thread("t", ThreadWorkspace::Local).unwrap();
        harness
    }

    fn in_memory(name: &str, script: Vec<ProviderOutput>) -> Self {
        Self::new(
            name,
            scratch_dir(name),
            Store::open_in_memory().unwrap(),
            script,
        )
    }

    fn create_thread(&self, id: &str, workspace: ThreadWorkspace) -> Result<(), CommandError> {
        self.create_thread_in(id, Some("p"), workspace)
    }

    fn create_thread_in(
        &self,
        id: &str,
        project_id: Option<&str>,
        workspace: ThreadWorkspace,
    ) -> Result<(), CommandError> {
        self.engine.dispatch(Command::ThreadCreate {
            thread_id: id.into(),
            project_id: project_id.map(str::to_owned),
            title: String::new(),
            workspace,
            provider: hoshi_core::default_provider(),
            model: Some("haiku".into()),
            effort: Some(Effort::Low),
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::AcceptEdits,
            plan_mode: false,
        })
    }

    fn send(&self, thread_id: &str, message_id: &str, text: &str) {
        self.engine
            .dispatch(Command::MessageSend {
                thread_id: thread_id.into(),
                message_id: message_id.into(),
                text: text.into(),
                attachments: Vec::new(),
                author: hoshi_core::MessageAuthor::User,
            })
            .unwrap();
    }

    fn wait_for<T>(&self, find: impl FnMut(Event) -> Option<T>) -> T {
        self.events.iter().find_map(find).unwrap()
    }

    fn wait_for_turn_end(&self) -> TurnOutcome {
        self.wait_for(|event| match event {
            Event::TurnCompleted { outcome, .. } => Some(outcome),
            _ => None,
        })
    }

    fn thread(&self, thread_id: &str) -> hoshi_core::Thread {
        self.engine
            .snapshot()
            .threads
            .into_iter()
            .find(|thread| thread.id == thread_id)
            .unwrap()
    }
}

#[test]
fn a_turn_s_background_commands_are_known_until_it_ends_and_can_be_stopped() {
    let harness = Harness::in_memory("background-commands", Vec::new());
    harness.send("t", "m1", "run it in the background");
    let turn_id = harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } => Some(turn_id),
        _ => None,
    });
    let task = BackgroundTask {
        task_id: "b1".into(),
        tool_call_id: Some("toolu_1".into()),
        description: "Start the dev server".into(),
        started_at: 1,
    };
    lock(&harness.engine.state).receive(
        "t",
        &turn_id,
        ProviderOutput::BackgroundTasks {
            tasks: vec![task.clone()],
            waiting: true,
        },
    );
    assert_eq!(
        harness.engine.snapshot().background_tasks,
        [ThreadBackgroundTasks {
            thread_id: "t".into(),
            tasks: vec![task],
            waiting: true,
        }]
    );

    harness
        .engine
        .dispatch(Command::BackgroundTaskStop {
            thread_id: "t".into(),
            task_id: "b1".into(),
        })
        .unwrap();

    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(harness.engine.snapshot().background_tasks.is_empty());
}

fn completed_turn() -> Vec<ProviderOutput> {
    vec![
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
        ProviderOutput::AssistantMessage {
            item_id: "a".into(),
            text: "done".into(),
        },
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    ]
}

/// The startup phases the app heard of, until the startup ended.
fn startup_phases(harness: &Harness) -> Vec<Option<StartupPhase>> {
    let mut phases = Vec::new();
    loop {
        let update = harness
            .startups
            .recv_timeout(Duration::from_secs(10))
            .expect("the startup goes on");
        assert_eq!(update.thread_id, "t");
        phases.push(update.phase);
        if update.phase.is_none() {
            return phases;
        }
    }
}

#[test]
fn a_turn_starts_connects_as_its_provider_says_and_settles_at_its_first_streamed_text() {
    let harness = Harness::in_memory(
        "startup",
        vec![
            ProviderOutput::SessionStarted {
                session_id: "s1".into(),
            },
            ProviderOutput::Startup {
                phase: Some(StartupPhase::Connecting),
            },
            ProviderOutput::TextDelta {
                item_id: "a".into(),
                delta: "Hi".into(),
            },
        ],
    );
    harness.send("t", "m1", "first");
    assert_eq!(
        startup_phases(&harness),
        [
            Some(StartupPhase::Starting),
            Some(StartupPhase::Connecting),
            None
        ]
    );
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(harness.startups.try_recv().is_err(), "it ended once");
}

#[test]
fn a_tool_call_s_end_settles_the_startup_too() {
    let harness = Harness::in_memory(
        "startup-tool-end",
        vec![
            ProviderOutput::SessionStarted {
                session_id: "s1".into(),
            },
            ProviderOutput::ToolCallCompleted {
                item_id: "c1".into(),
                output: "done".into(),
                is_error: false,
                detail: None,
            },
        ],
    );
    harness.send("t", "m1", "first");
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
}

#[test]
fn a_provider_that_is_up_ends_the_startup_before_its_first_output() {
    let harness = Harness::in_memory(
        "startup-up",
        vec![
            ProviderOutput::SessionStarted {
                session_id: "s1".into(),
            },
            ProviderOutput::Startup { phase: None },
        ],
    );
    harness.send("t", "m1", "first");
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(harness.startups.try_recv().is_err(), "it ended once");
}

#[test]
fn a_turn_that_ends_before_any_output_ends_its_startup() {
    let harness = Harness::in_memory(
        "startup-ended",
        vec![ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        }],
    );
    harness.send("t", "m1", "first");
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
}

#[test]
fn a_turn_runs_in_the_project_root_and_the_next_one_resumes_its_session() {
    let harness = Harness::in_memory("resume", completed_turn());

    harness.send("t", "m1", "first");
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    harness.send("t", "m2", "second");
    harness.wait_for_turn_end();

    let request = |prompt: &str, resume: Option<&str>| Request {
        cwd: harness.root.clone(),
        prompt: prompt.into(),
        resume: resume.map(Into::into),
        resume_at: None,
        model: Some("haiku".into()),
        attachments: Vec::new(),
        instructions: Some(delegation::instructions(0, true, false, false, true)),
        subagent_effort: SubagentEffort::AgentDecides,
    };
    assert_eq!(
        *harness.adapter.requests.lock().unwrap(),
        [request("first", None), request("second", Some("s1"))]
    );
    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);
    assert_eq!(harness.engine.transcript("t", None).unwrap().items.len(), 4);
}

#[test]
fn a_chat_runs_in_its_own_folder_which_goes_away_with_it() {
    let harness = Harness::in_memory("chat", completed_turn());
    harness
        .create_thread_in("chat-1", None, ThreadWorkspace::Local)
        .unwrap();

    harness.send("chat-1", "m1", "hello");
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);

    let folder = harness.data_dir.join("chats").join("chat-1");
    let request = harness.adapter.requests.lock().unwrap()[0].clone();
    assert_eq!(PathBuf::from(&request.cwd), folder);
    assert!(folder.is_dir());
    let instructions = request.instructions.unwrap();
    assert!(instructions.contains("delegate_task"));
    assert!(!instructions.contains("watch_pull_request"));
    {
        let mut state = lock(&harness.engine.state);
        assert!(!state.offers_tool("chat-1", "watch_pull_request"));
        let isolated = state.call_tool(
            "chat-1",
            "delegate_task",
            &serde_json::json!({ "task": "look", "isolation": "worktree" }),
        );
        assert!(isolated.is_err());
    }
    assert_eq!(
        harness.create_thread_in("chat-2", None, ThreadWorkspace::NewWorktree),
        Err(CommandError::ChatNotLocal {
            thread_id: "chat-2".into()
        })
    );
    assert_eq!(
        harness.engine.search_paths(None, None, "").unwrap(),
        Vec::new()
    );

    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "chat-1".into(),
        })
        .unwrap();
    assert!(!folder.exists());
}

#[test]
fn a_sent_image_reaches_the_provider_and_goes_away_with_its_thread() {
    let harness = Harness::in_memory("image", completed_turn());
    let image = harness
        .engine
        .save_image("shot.png", "image/png", "cG5n")
        .unwrap();

    harness
        .engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "m1".into(),
            text: "look".into(),
            attachments: vec![image.clone()],
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    harness.wait_for_turn_end();
    let sent = harness.adapter.requests.lock().unwrap()[0].attachments[0].clone();
    let path = sent.path.expect("the image's file");

    assert_eq!(sent.attachment, image);
    assert!(path.exists());
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn removing_a_project_forgets_what_the_engine_kept_for_its_threads() {
    let harness = Harness::in_memory("project-removed", completed_turn());
    {
        let mut state = lock(&harness.engine.state);
        let message = || QueuedMessage {
            id: "m1".into(),
            text: "later".into(),
            attachments: Vec::new(),
            from_user: true,
            author: hoshi_core::MessageAuthor::User,
            held: false,
            to: None,
            sent_on: None,
        };
        state
            .queued
            .entry("t".into())
            .or_default()
            .push_back(message());
        state.after_compaction.insert("t".into(), message());
        state.watches.insert("t".into(), Default::default());
        state.pending_wakes.insert(
            "t".into(),
            vec![Wake {
                update: hoshi_core::PullRequestUpdate::default(),
                text: "news".into(),
            }],
        );
    }

    harness
        .engine
        .dispatch(Command::ProjectRemove {
            project_id: "p".into(),
        })
        .unwrap();

    let state = lock(&harness.engine.state);
    assert!(state.model.thread("t").is_none());
    assert!(state.queued.is_empty());
    assert!(state.after_compaction.is_empty());
    assert!(state.watches.is_empty());
    assert!(state.pending_wakes.is_empty());
}

fn titled_harness(name: &str) -> Harness {
    let harness = Harness::in_memory(name, completed_turn());
    harness.engine.set_adapter(Some(Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: completed_turn(),
        title: Some("Empty TSX Snippet".into()),
        responses: Arc::default(),
        steers: None,
        finishers: Mutex::default(),
    })));
    harness
}

#[test]
fn a_first_message_gets_a_generated_title() {
    let harness = titled_harness("generated-title");

    harness.send("t", "m1", "```tsx\n```");

    let title = harness.wait_for(|event| match event {
        Event::ThreadTitleSet { title, .. } if !title.is_empty() => Some(title),
        _ => None,
    });
    assert_eq!(title, "Empty TSX Snippet");
}

/// A fake adapter answering as another provider.
struct OtherProvider(Arc<FakeAdapter>);

const OTHER_PROVIDER: &str = "copilot";

impl ProviderAdapter for OtherProvider {
    fn provider(&self) -> &'static str {
        OTHER_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        self.0.models()
    }

    fn generate_title(&self, request: &TitleRequest) -> Option<hoshi_providers::GeneratedTitle> {
        self.0.generate_title(request)
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        self.0.start_turn(request, sink)
    }
}

fn fake(title: Option<&str>) -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: completed_turn(),
        title: title.map(str::to_owned),
        responses: Arc::default(),
        steers: None,
        finishers: Mutex::default(),
    })
}

#[test]
fn a_thread_runs_on_the_provider_it_chose() {
    let harness = Harness::in_memory("other-provider", completed_turn());
    let (default, other) = (fake(None), fake(None));
    harness.engine.set_adapters(vec![
        default.clone(),
        Arc::new(OtherProvider(other.clone())),
    ]);
    harness
        .engine
        .dispatch(Command::ThreadModelSet {
            thread_id: "t".into(),
            provider: OTHER_PROVIDER.into(),
            model: Some("gpt-6.1-sol".into()),
            effort: None,
            fast_mode: false,
            ultracode: false,
        })
        .unwrap();

    harness.send("t", "m1", "hi");
    harness.wait_for_turn_end();

    assert!(default.requests.lock().unwrap().is_empty());
    let requests = other.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model.as_deref(), Some("gpt-6.1-sol"));
}

#[test]
fn limits_a_turn_reports_are_its_threads_provider_s() {
    let harness = Harness::in_memory("limits-by-provider", completed_turn());
    let window = |kind, used_percent| hoshi_core::UsageWindow {
        kind,
        model: None,
        used_percent,
        window_minutes: 300,
        resets_at: None,
    };
    let reported = |windows| {
        ProviderOutput::UsageLimits(UsageLimits {
            windows,
            banked_resets: None,
            account: None,
            extra_usage: None,
        })
    };
    let mut script = completed_turn();
    script.insert(
        1,
        reported(vec![
            window(hoshi_core::UsageWindowKind::Session, 70),
            window(hoshi_core::UsageWindowKind::Weekly, 40),
        ]),
    );
    script.insert(
        2,
        reported(vec![window(hoshi_core::UsageWindowKind::Session, 100)]),
    );
    let other = Arc::new(FakeAdapter {
        script,
        ..Arc::into_inner(fake(None)).unwrap()
    });
    harness
        .engine
        .set_adapters(vec![fake(None), Arc::new(OtherProvider(other))]);
    harness
        .engine
        .dispatch(Command::ThreadModelSet {
            thread_id: "t".into(),
            provider: OTHER_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
        })
        .unwrap();

    harness.send("t", "m1", "hi");
    harness.wait_for_turn_end();

    assert_eq!(harness.engine.known_usage_limits(), None);
    let limits = harness
        .engine
        .known_usage_limits_of(OTHER_PROVIDER)
        .unwrap();
    let used: Vec<u8> = limits.windows.iter().map(|w| w.used_percent).collect();
    assert_eq!(used, [100, 40]);
    let status = harness.engine.providers_status();
    assert_eq!(status.usage_limits.get(OTHER_PROVIDER), Some(&limits));
    assert!(!status.usage_limits.contains_key(DEFAULT_PROVIDER));
}

#[test]
fn each_provider_is_asked_for_its_own_limits() {
    let data_dir = scratch_dir("limits-each-provider");
    let engine = Engine::open(&data_dir, Arc::new(|_| {})).unwrap();
    let (claude, other) = (
        Arc::new(LimitsAdapter {
            asks: Mutex::new(0),
        }),
        Arc::new(LimitsAdapter {
            asks: Mutex::new(9),
        }),
    );
    engine.set_adapters(vec![claude.clone(), Arc::new(OtherLimits(other.clone()))]);

    assert_eq!(
        engine.usage_limits(false).unwrap().windows[0].used_percent,
        1
    );
    let others = engine.usage_limits_of(OTHER_PROVIDER, false).unwrap();
    assert_eq!(others.windows[0].used_percent, 10);
    assert_eq!(engine.usage_limits_of("codex", false), None);
    assert_eq!(*claude.asks.lock().unwrap(), 1);
    assert_eq!(*other.asks.lock().unwrap(), 10);
    assert_eq!(engine.usage_limit_providers(), Vec::<String>::new());
    drop(engine);

    let restarted = Engine::open(&data_dir, Arc::new(|_| {})).unwrap();
    assert_eq!(
        restarted.known_usage_limits_of(OTHER_PROVIDER),
        Some(others)
    );
}

/// Limits answered as another provider.
struct OtherLimits(Arc<LimitsAdapter>);

impl ProviderAdapter for OtherLimits {
    fn provider(&self) -> &'static str {
        OTHER_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        self.0.usage_limits()
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        self.0.start_turn(request, sink)
    }
}

#[test]
fn a_thread_on_a_disabled_provider_fails_its_turn() {
    let harness = Harness::in_memory("disabled-other", completed_turn());
    harness
        .engine
        .dispatch(Command::ThreadModelSet {
            thread_id: "t".into(),
            provider: OTHER_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
        })
        .unwrap();

    harness.send("t", "m1", "hi");

    assert_eq!(
        harness.wait_for_turn_end(),
        TurnOutcome::Failed {
            reason: TurnFailure::ProviderDisabled
        }
    );
}

#[test]
fn titles_come_from_the_provider_the_settings_name() {
    let harness = Harness::in_memory("other-titles", completed_turn());
    harness.engine.set_adapters(vec![
        fake(Some("From Claude")),
        Arc::new(OtherProvider(fake(Some("From Copilot")))),
    ]);
    harness.engine.set_thread_titles(ThreadTitleSettings {
        provider: Some(OTHER_PROVIDER.into()),
        ..ThreadTitleSettings::default()
    });

    harness.send("t", "m1", "fix the login bug");

    let title = harness.wait_for(|event| match event {
        Event::ThreadTitleSet { title, .. } if title != "fix the login bug" => Some(title),
        _ => None,
    });
    assert_eq!(title, "From Copilot");
}

#[test]
fn titles_can_be_turned_off_but_still_regenerated_on_request() {
    let harness = titled_harness("titles-off");
    harness.engine.set_thread_titles(ThreadTitleSettings {
        generate: false,
        ..ThreadTitleSettings::default()
    });
    harness.send("t", "m1", "fix the login bug");
    harness.wait_for_turn_end();
    assert_eq!(harness.thread("t").title, "fix the login bug");

    harness.engine.regenerate_title("t").unwrap();

    let title = harness.wait_for(|event| match event {
        Event::ThreadTitleSet { title, .. } => Some(title),
        _ => None,
    });
    assert_eq!(title, "Empty TSX Snippet");
}

#[test]
fn interrupting_stops_the_turn() {
    let harness = Harness::in_memory("interrupt", Vec::new());
    harness.send("t", "m1", "long task");

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);
}

#[test]
fn a_disabled_provider_fails_the_turn() {
    let harness = Harness::in_memory("disabled", completed_turn());
    harness.engine.set_adapter(None);

    harness.send("t", "m1", "hi");

    assert_eq!(
        harness.wait_for_turn_end(),
        TurnOutcome::Failed {
            reason: TurnFailure::ProviderDisabled
        }
    );
    assert_eq!(harness.thread("t").status, ThreadStatus::Error);
}

#[test]
fn empty_folders_of_chats_never_started_go_at_start() {
    let data_dir = scratch_dir("chat-folders-data");
    let chats = data_dir.join("chats");
    std::fs::create_dir_all(chats.join("never-sent")).unwrap();
    std::fs::create_dir_all(chats.join("kept")).unwrap();
    std::fs::write(chats.join("kept").join("notes.txt"), "keep").unwrap();
    let notify: Notify = Arc::new(|_| {});
    let _engine = Engine::from_store(Store::open_in_memory().unwrap(), &data_dir, notify).unwrap();
    assert!(!chats.join("never-sent").exists());
    assert!(chats.join("kept").join("notes.txt").exists());
}

#[test]
fn a_drafts_terminal_lives_through_other_commands_and_goes_with_its_thread() {
    let harness = Harness::in_memory("draft-terminal", Vec::new());
    let sink = || -> TerminalSink { Box::new(|_| {}) };
    let attach = harness
        .engine
        .open_draft_terminal("d1", Some("p"), "draft-term", (80, 24), sink())
        .unwrap();
    assert_eq!(attach.cwd, harness.root);
    let chat = harness
        .engine
        .open_draft_terminal("d2", None, "chat-term", (80, 24), sink())
        .unwrap();
    assert_eq!(
        PathBuf::from(chat.cwd),
        harness.data_dir.join("chats").join("d2")
    );

    harness
        .engine
        .dispatch(Command::ThreadVisit {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(harness.engine.write_terminal("draft-term", "").is_ok());
    assert!(harness.engine.write_terminal("chat-term", "").is_ok());

    harness.create_thread("d1", ThreadWorkspace::Local).unwrap();
    assert!(harness.engine.write_terminal("draft-term", "").is_ok());
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "d1".into(),
        })
        .unwrap();
    assert!(harness.engine.write_terminal("draft-term", "").is_err());
    assert!(harness.engine.write_terminal("chat-term", "").is_ok());
    harness.engine.close_terminal("chat-term");
}

#[test]
fn a_chat_whose_folder_cannot_be_made_fails_its_turn() {
    let harness = Harness::in_memory("chat-no-folder", completed_turn());
    std::fs::write(harness.data_dir.join("chats"), "not a folder").unwrap();
    harness
        .create_thread_in("chat-1", None, ThreadWorkspace::Local)
        .unwrap();

    harness.send("chat-1", "m1", "hello");

    assert!(matches!(
        harness.wait_for_turn_end(),
        TurnOutcome::Failed {
            reason: TurnFailure::SpawnFailed { .. }
        }
    ));
    assert_eq!(harness.thread("chat-1").status, ThreadStatus::Error);
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
}

#[test]
fn a_turn_left_running_by_a_crash_is_closed_on_startup() {
    let dir = scratch_dir("crash");
    let database = dir.join("state.sqlite");
    let harness = Harness::new("crash", dir, Store::open(&database).unwrap(), Vec::new());
    harness.send("t", "m1", "long task");
    drop(harness);

    let engine = Engine::from_store(
        Store::open(&database).unwrap(),
        &scratch_dir("crash-reopened"),
        Arc::new(|_| {}),
    )
    .unwrap();

    let thread = &engine.snapshot().threads[0];
    assert_eq!(thread.status, ThreadStatus::Idle);
    assert_eq!(thread.active_turn_id, None);
    assert!(!thread.has_unseen_turn());
    drop(engine);
    let reopened = Store::open(&database).unwrap().snapshot().unwrap();
    assert!(!reopened.threads[0].has_unseen_turn());
}

/// The engine on `database` again, as after a restart, with a fresh fake provider.
fn reopen(name: &str, database: &Path) -> (Engine, Arc<FakeAdapter>, Receiver<Event>) {
    let (sender, events) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Event(envelope) = notification {
            let _ = sender.send(envelope.event);
        }
    });
    let engine = Engine::from_store(
        Store::open(database).unwrap(),
        &scratch_dir(&format!("{name}-reopened")),
        notify,
    )
    .unwrap();
    let adapter = adapter(None);
    engine.set_adapter(Some(adapter.clone()));
    // Threads a restart cut short then go on at once instead of waiting for it.
    wait_until(|| {
        let state = lock(&engine.state);
        state
            .model
            .projects()
            .all(|project| state.origins_read.contains_key(&project.id))
    });
    (engine, adapter, events)
}

#[test]
fn the_last_merged_cleanup_survives_a_restart() {
    let dir = scratch_dir("merged-cleanup-restart");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "merged-cleanup-restart",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    let cleanup = harness.engine.delete_merged_worktrees();
    drop(harness);

    let (engine, ..) = reopen("merged-cleanup-restart", &database);
    assert_eq!(engine.merged_cleanup(), Some(cleanup));
}

/// Once the engine is done starting it.
fn wait_for_turn_start(engine: &Engine, events: &Receiver<Event>) -> String {
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            Event::TurnStarted { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .unwrap();
    engine.snapshot();
    turn_id
}

/// Why hoshi sent the message that opened turn `turn_id` of thread "t" by itself.
fn resumption(engine: &Engine, turn_id: &str) -> Option<hoshi_core::Resumption> {
    match engine.thread_item("t", turn_id).unwrap()?.content {
        ItemContent::UserMessage { resumed, .. } => resumed,
        _ => None,
    }
}

fn session_started(harness: &Harness) {
    harness.wait_for(|event| matches!(event, Event::SessionAttached { .. }).then_some(()));
}

#[test]
fn a_turn_a_restart_cut_short_goes_on_once_told_of_the_subagent_it_lost() {
    let dir = scratch_dir("restart-continues");
    let database = dir.join("state.sqlite");
    let script = vec![
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
        ProviderOutput::ToolCallStarted {
            item_id: "toolu_a".into(),
            name: "Agent".into(),
            input: serde_json::json!({ "description": "Count the files" }).to_string(),
        },
    ];
    let harness = Harness::new(
        "restart-continues",
        dir,
        Store::open(&database).unwrap(),
        script,
    );
    harness.send("t", "m1", "count them");
    harness.wait_for(|event| match event {
        Event::ItemAdded { item } if item.id == "toolu_a" => Some(()),
        _ => None,
    });
    drop(harness);

    let (engine, adapter, events) = reopen("restart-continues", &database);
    assert_eq!(engine.snapshot().threads[0].active_turn_id, None);
    engine.continue_cut_threads();
    wait_for_turn_start(&engine, &events);
    engine.continue_cut_threads();

    let requests = adapter.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].resume.as_deref(), Some("s1"));
    assert_eq!(
        requests[0].prompt,
        format!(
            "{}\n- subagent: Count the files (id toolu_a)\n\n{}",
            recovery::CUT_WORK_NOTE,
            recovery::CONTINUE_PROMPT
        )
    );
}

#[test]
fn a_project_s_own_setting_decides_whether_its_threads_go_on_after_a_restart() {
    let cases = [
        (false, Some(true), true),
        (true, Some(false), false),
        (false, None, false),
    ];
    for (case, (global, own, continues)) in cases.into_iter().enumerate() {
        let name = format!("restart-project-{case}");
        let dir = scratch_dir(&name);
        let database = dir.join("state.sqlite");
        let script = vec![ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        }];
        let harness = Harness::new(&name, dir, Store::open(&database).unwrap(), script);
        harness
            .engine
            .dispatch(Command::ProjectSettingsSet {
                project_id: "p".into(),
                settings: hoshi_core::ProjectSettings {
                    continue_after_restart: own,
                },
            })
            .unwrap();
        harness.send("t", "m1", "work");
        session_started(&harness);
        drop(harness);

        let (engine, adapter, events) = reopen(&name, &database);
        engine.set_continue_after_restart(global);
        let effective = engine.continue_after_restart_in(Some("p"));
        assert_eq!(effective.value, continues, "case {case}");
        let source = match own {
            Some(_) => hoshi_core::SettingSource::Project,
            None => hoshi_core::SettingSource::Global,
        };
        assert_eq!(effective.source, source, "case {case}");
        engine.continue_cut_threads();
        if continues {
            assert!(next_turn_start(&events).is_some(), "case {case}");
            engine.snapshot();
        }
        assert_eq!(
            adapter.requests.lock().unwrap().len(),
            usize::from(continues),
            "case {case}"
        );
        if !continues {
            assert!(engine.thread_queue("t").can_resume, "case {case}");
        }
    }
}

#[test]
fn a_restart_s_cut_commands_reach_the_next_message_when_threads_do_not_go_on() {
    let dir = scratch_dir("restart-note");
    let database = dir.join("state.sqlite");
    let script = vec![ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    }];
    let harness = Harness::new("restart-note", dir, Store::open(&database).unwrap(), script);
    harness.send("t", "m1", "start the dev server");
    session_started(&harness);
    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::BackgroundTasks {
            tasks: vec![dev_server()],
            waiting: false,
        },
    );
    drop(harness);

    let (engine, adapter, events) = reopen("restart-note", &database);
    engine.set_continue_after_restart(false);
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());
    let send = |message_id: &str, text: &str| {
        engine
            .dispatch(Command::MessageSend {
                thread_id: "t".into(),
                message_id: message_id.into(),
                text: text.into(),
                attachments: Vec::new(),
                author: hoshi_core::MessageAuthor::User,
            })
            .unwrap();
        wait_for_turn_start(&engine, &events);
    };
    send("m2", "is it up?");
    finish(&adapter, 0, TurnOutcome::Completed);
    send("m3", "and now?");

    let prompts = prompts(&adapter);
    assert_eq!(
        prompts[0],
        format!(
            "{}\n- shell: Start the dev server (id b1)\n\nUser message:\nis it up?",
            recovery::CUT_WORK_NOTE
        )
    );
    assert_eq!(prompts[1], "and now?");
}

#[test]
fn messages_queued_before_a_restart_wait_for_the_user_then_follow() {
    let dir = scratch_dir("restart-queue");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "restart-queue",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    harness.engine.set_adapter(Some(adapter(None)));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    drop(harness);

    let (engine, adapter, events) = reopen("restart-queue", &database);
    engine.continue_cut_threads();
    let held: Vec<_> = engine
        .held_queue("t")
        .into_iter()
        .map(|message| message.message_id)
        .collect();
    assert_eq!(held, ["m2"]);
    assert!(adapter.requests.lock().unwrap().is_empty());

    engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "m3".into(),
            text: "and this".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    assert_eq!(wait_for_turn_start(&engine, &events), "m3");
    finish(&adapter, 0, TurnOutcome::Completed);
    assert_eq!(wait_for_turn_start(&engine, &events), "m2");

    assert_eq!(prompts(&adapter), ["and this", "also this"]);
    assert!(engine.held_queue("t").is_empty());
}

#[test]
fn a_message_held_for_a_compaction_a_restart_cut_short_still_goes() {
    let dir = scratch_dir("restart-compaction");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "restart-compaction",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    harness.engine.set_adapter(Some(adapter(None)));
    harness
        .engine
        .compact_then_send("t", "m1", "carry on".into(), Vec::new())
        .unwrap();
    drop(harness);

    let (engine, adapter, events) = reopen("restart-compaction", &database);
    let compactions: Vec<_> = engine
        .transcript("t", None)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            ItemContent::Compaction { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(compactions, [hoshi_core::CompactionStatus::Failed]);
    engine.continue_cut_threads();
    let held = engine.snapshot().held_messages;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].message_id, "m1");

    engine.send_held_message_now("t").unwrap();

    assert_eq!(wait_for_turn_start(&engine, &events), "m1");
    assert_eq!(prompts(&adapter), ["carry on"]);
    assert!(engine.snapshot().held_messages.is_empty());
}

#[test]
fn reopening_closes_orphaned_running_compactions_on_idle_threads() {
    let dir = scratch_dir("restart-orphan-compaction");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "restart-orphan-compaction",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    let orphan = Event::ItemAdded {
        item: hoshi_core::ThreadItem {
            id: "old-turn:compaction".into(),
            thread_id: "t".into(),
            created_at: now(),
            content: ItemContent::Compaction {
                status: hoshi_core::CompactionStatus::Running,
                before_tokens: None,
                after_tokens: None,
                error: None,
                unsupported: false,
            },
        },
    };
    lock(&harness.engine.state)
        .commit(&[orphan], &now())
        .unwrap();
    assert!(harness.thread("t").active_turn_id.is_none());
    drop(harness);

    let (engine, _, _) = reopen("restart-orphan-compaction", &database);
    let compactions: Vec<_> = engine
        .transcript("t", None)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|item| match item.content {
            ItemContent::Compaction { status, .. } => Some((item.id, status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        compactions,
        [(
            "old-turn:compaction".into(),
            hoshi_core::CompactionStatus::Failed
        )]
    );
}

fn usage_limited(resets_at: &str) -> TurnOutcome {
    TurnOutcome::Failed {
        reason: TurnFailure::UsageLimited {
            detail: "limit reached".into(),
            resets_at: Some(resets_at.into()),
        },
    }
}

#[test]
fn a_usage_limit_holds_the_queue_and_the_thread_goes_on_once_it_resets() {
    let dir = scratch_dir("usage-limit");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "usage-limit",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    let first = adapter(None);
    harness.engine.set_adapter(Some(first.clone()));
    harness.send("t", "m1", "long task");
    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
    );
    harness.send("t", "m2", "also this");
    let reset = Utc::now() + chrono::Duration::hours(1);
    let reset_ms = reset.timestamp_millis() as u64;
    finish(&first, 0, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    assert_eq!(first.requests.lock().unwrap().len(), 1);
    // The turn's end is told before its usage limit is saved, under the same lock.
    drop(lock(&harness.engine.state));
    drop(harness);

    let (engine, adapter, events) = reopen("usage-limit", &database);
    let held: Vec<_> = engine
        .held_queue("t")
        .into_iter()
        .map(|message| message.message_id)
        .collect();
    assert_eq!(held, ["m2"]);
    lock(&engine.state).resume_limited_threads(reset_ms);
    assert!(adapter.requests.lock().unwrap().is_empty());
    engine.set_resume_after_usage_limit(true);
    lock(&engine.state).resume_limited_threads(reset_ms - 1);
    assert!(adapter.requests.lock().unwrap().is_empty());
    assert!(engine.usage_limit_resume("t").is_some());

    lock(&engine.state).resume_limited_threads(reset_ms);
    wait_for_turn_start(&engine, &events);
    lock(&engine.state).resume_limited_threads(reset_ms);
    finish(&adapter, 0, TurnOutcome::Completed);
    events
        .iter()
        .find(|event| matches!(event, Event::TurnCompleted { .. }))
        .unwrap();
    assert_eq!(engine.held_queue("t").len(), 1);

    engine.resume_queue("t");
    assert_eq!(wait_for_turn_start(&engine, &events), "m2");
    assert_eq!(
        prompts(&adapter),
        [recovery::LIMIT_RESET_PROMPT, "also this"]
    );
    assert_eq!(
        adapter.requests.lock().unwrap()[0].resume.as_deref(),
        Some("s1")
    );
}

fn snooze(engine: &Engine, until: chrono::DateTime<Utc>) -> Result<(), CommandError> {
    engine.dispatch(Command::ThreadSnooze {
        thread_id: "t".into(),
        until: until.to_rfc3339(),
    })
}

#[test]
fn a_running_turn_can_be_snoozed_but_not_a_message_the_user_queued() {
    let harness = Harness::in_memory("snooze-queue", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    let later = Utc::now() + chrono::Duration::hours(1);
    harness.send("t", "m1", "long task");
    snooze(&harness.engine, later).unwrap();
    assert!(harness.thread("t").snoozed_until.is_some());

    lock(&harness.engine.state)
        .queued
        .entry("t".into())
        .or_default()
        .push_back(QueuedMessage {
            id: "news".into(),
            text: "the pull request changed".into(),
            attachments: Vec::new(),
            from_user: false,
            author: hoshi_core::MessageAuthor::Hoshi,
            held: false,
            to: None,
            sent_on: None,
        });
    snooze(&harness.engine, later).unwrap();

    harness.send("t", "m2", "also this");
    assert_eq!(harness.thread("t").snoozed_until, None);
    assert_eq!(
        snooze(&harness.engine, later),
        Err(CommandError::MessageQueued {
            thread_id: "t".into()
        })
    );
}

#[test]
fn a_snoozed_thread_does_not_go_on_after_a_restart() {
    let dir = scratch_dir("snooze-restart");
    let database = dir.join("state.sqlite");
    let script = vec![ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    }];
    let harness = Harness::new(
        "snooze-restart",
        dir,
        Store::open(&database).unwrap(),
        script,
    );
    harness.send("t", "m1", "long task");
    session_started(&harness);
    snooze(&harness.engine, Utc::now() + chrono::Duration::hours(1)).unwrap();
    drop(harness);

    let (engine, adapter, _events) = reopen("snooze-restart", &database);
    engine.continue_cut_threads();

    assert!(adapter.requests.lock().unwrap().is_empty());
}

#[test]
fn a_snoozed_thread_does_not_compact_while_idle() {
    let harness = Harness::in_memory("snooze-compact", large_cached_turn());
    harness
        .engine
        .set_idle_compaction(IdleCompaction::BeforeCacheExpires);
    harness.send("t", "m1", "work");
    harness.wait_for_turn_end();
    let at = lock(&harness.engine.state).idle_compactions["t"];
    snooze(&harness.engine, Utc::now() + chrono::Duration::hours(1)).unwrap();

    lock(&harness.engine.state).compact_idle_threads(at);

    assert_eq!(prompts(&harness.adapter), ["work"]);
}

#[test]
fn a_usage_limit_snoozes_until_its_reset_and_waking_keeps_the_resumption() {
    let harness = Harness::in_memory("snooze-limit", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
    );
    let reset = Utc::now() + chrono::Duration::hours(1);
    let reset_ms = reset.timestamp_millis() as u64;
    finish(&adapter, 0, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    assert_eq!(harness.thread("t").snoozed_until, None);

    harness.engine.set_snooze_until_limit_resets(true);
    harness.send("t", "m2", "go on");
    finish(&adapter, 1, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    let thread = harness.thread("t");
    let until = chrono::DateTime::parse_from_rfc3339(thread.snoozed_until.as_deref().unwrap());
    assert_eq!(until.unwrap().timestamp_millis(), reset.timestamp_millis());
    assert!(harness.engine.usage_limit_snoozed("t"));

    harness.engine.set_resume_after_usage_limit(true);
    lock(&harness.engine.state).resume_limited_threads(reset_ms - 1);
    harness
        .engine
        .dispatch(Command::ThreadWake {
            thread_id: "t".into(),
        })
        .unwrap();
    assert_eq!(harness.thread("t").snoozed_until, None);
    assert!(harness.thread("t").last_snooze_wake_at.is_some());
    assert!(!harness.engine.usage_limit_snoozed("t"));
    assert!(harness.engine.usage_limit_resume("t").is_some());

    snooze(&harness.engine, reset + chrono::Duration::hours(1)).unwrap();
    lock(&harness.engine.state).resume_limited_threads(reset_ms);
    assert_eq!(adapter.requests.lock().unwrap().len(), 2);

    lock(&harness.engine.state).resume_limited_threads(reset_ms + 2 * 60 * 60 * 1000);
    let turn_id = harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id != "m2" => Some(turn_id),
        _ => None,
    });
    assert_eq!(prompts(&adapter)[2], recovery::LIMIT_RESET_PROMPT);
    assert_eq!(
        resumption(&harness.engine, &turn_id),
        Some(hoshi_core::Resumption::UsageLimitReset)
    );
}

#[test]
fn a_task_s_answer_waits_while_its_parent_is_held_by_a_failure() {
    let harness = Harness::in_memory("held-answer", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    delegate(&harness, serde_json::json!({ "task": "count the files" }));
    finish(&adapter, 0, usage_limited("2020-01-01T00:00:00Z"));
    harness.wait_for_turn_end();

    child_turn_ends(&harness, &adapter, 1);

    assert_eq!(adapter.requests.lock().unwrap().len(), 2);
    assert_eq!(harness.thread("t").active_turn_id, None);
    assert_eq!(harness.engine.held_queue("t").len(), 1);
    harness.send("t", "m2", "go on");
    finish(&adapter, 2, TurnOutcome::Completed);
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id != "m2" => Some(()),
        _ => None,
    });
    harness.thread("t");
    assert!(prompts(&adapter)[3].starts_with("Delegated task"));
}

#[test]
fn a_turn_that_fails_to_resume_its_session_keeps_it_for_a_retry() {
    let harness = Harness::in_memory("resume-failed", completed_turn());
    harness.send("t", "m1", "first");
    harness.wait_for_turn_end();
    let failing = Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: vec![
            ProviderOutput::SessionStarted {
                session_id: "s2".into(),
            },
            turn_failed(TurnFailure::ResumeFailed {
                detail: "no conversation found".into(),
            }),
        ],
        title: None,
        responses: Arc::default(),
        steers: None,
        finishers: Mutex::default(),
    });
    harness.engine.set_adapter(Some(failing.clone()));

    harness.send("t", "m2", "second");
    harness.wait_for_turn_end();

    assert_eq!(
        failing.requests.lock().unwrap()[0].resume.as_deref(),
        Some("s1")
    );
    assert_eq!(harness.thread("t").session_id.as_deref(), Some("s1"));
}

fn approval_requested() -> Vec<ProviderOutput> {
    vec![ProviderOutput::RequestOpened {
        request_id: "r1".into(),
        content: ItemContent::Approval {
            tool_call_id: None,
            tool_name: "Bash".into(),
            input: "{}".into(),
            reason: None,
            can_accept_for_session: true,
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        },
    }]
}

#[test]
fn an_answer_reaches_the_turn_that_asked() {
    let harness = Harness::in_memory("answer", approval_requested());
    harness.send("t", "m1", "run the tests");
    harness.wait_for(|event| match event {
        Event::ThreadStatusSet { status, .. } => Some(status),
        _ => None,
    });
    assert_eq!(harness.thread("t").status, ThreadStatus::WaitingForInput);

    let response = RequestResponse::Decision {
        decision: ApprovalDecision::AcceptForSession,
        feedback: None,
    };
    harness
        .engine
        .dispatch(Command::RequestRespond {
            answer_attachments: Vec::new(),
            thread_id: "t".into(),
            request_id: "r1".into(),
            response: response.clone(),
        })
        .unwrap();

    assert_eq!(
        *harness.adapter.responses.lock().unwrap(),
        vec![("r1".to_owned(), response)]
    );
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    assert!(harness.engine.snapshot().pending_requests.is_empty());
}

#[test]
fn a_request_left_open_by_a_crash_is_cancelled_on_startup() {
    let dir = scratch_dir("crash-request");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "crash-request",
        dir,
        Store::open(&database).unwrap(),
        approval_requested(),
    );
    harness.send("t", "m1", "run the tests");
    harness.wait_for(|event| match event {
        Event::ThreadStatusSet { .. } => Some(()),
        _ => None,
    });
    drop(harness);

    let engine = Engine::from_store(
        Store::open(&database).unwrap(),
        &scratch_dir("crash-request-reopened"),
        Arc::new(|_| {}),
    )
    .unwrap();

    assert!(engine.snapshot().pending_requests.is_empty());
    let items = engine.transcript("t", None).unwrap().items;
    let request = items.iter().find(|item| item.id == "r1").unwrap();
    assert_eq!(
        request.content.request_status(),
        Some(RequestStatus::Cancelled)
    );
    assert_eq!(engine.snapshot().threads[0].status, ThreadStatus::Idle);
}

#[test]
fn a_custom_answer_references_its_image_once_on_the_waiting_turn() {
    for native in [false, true] {
        let harness = Harness::in_memory(
            if native {
                "question-native-image"
            } else {
                "question-image"
            },
            vec![ProviderOutput::RequestOpened {
                request_id: "q1".into(),
                content: ItemContent::Questions {
                    questions: ["Color?", "Shape?"]
                        .into_iter()
                        .map(|question| hoshi_core::Question {
                            header: String::new(),
                            question: question.into(),
                            options: Vec::new(),
                            multi_select: false,
                        })
                        .collect(),
                    status: RequestStatus::Pending,
                    answers: None,
                    answer_attachments: Vec::new(),
                },
            }],
        );
        let steers = Arc::new(Mutex::new(Vec::new()));
        let active = if native {
            let active = Arc::new(FakeAdapter {
                requests: Mutex::default(),
                script: harness.adapter.script.clone(),
                title: None,
                responses: Arc::default(),
                steers: Some(steers.clone()),
                finishers: Mutex::default(),
            });
            harness.engine.set_adapter(Some(active.clone()));
            active
        } else {
            harness.adapter.clone()
        };
        harness.send("t", "m1", "paint it");
        harness.wait_for(|event| match event {
            Event::ThreadStatusSet { .. } => Some(()),
            _ => None,
        });
        let image = harness
            .engine
            .save_image("sample.png", "image/png", "cG5n")
            .unwrap();
        let path = harness.engine.attachment_path(&image).unwrap();
        let answers = vec!["Green".to_owned(), "Match this".to_owned()];
        {
            let mut state = lock(&harness.engine.state);
            assert!(state.turns.get_mut("t").unwrap().questions.remove("q1"));
            let command = || Command::RequestRespond {
                thread_id: "t".into(),
                request_id: "q1".into(),
                response: RequestResponse::Answers {
                    answers: answers.clone(),
                },
                answer_attachments: vec![vec![], vec![image.clone()]],
            };
            let err = state.run_command(command());
            assert!(matches!(err, Err(CommandError::ThreadBusy { .. })));
            assert!(state.model.pending_request("q1").is_some());
            assert!(steers.lock().unwrap().is_empty());
            assert!(active.responses.lock().unwrap().is_empty());
            state
                .turns
                .get_mut("t")
                .unwrap()
                .questions
                .insert("q1".into());

            let path = harness.data_dir.join("rejected.sqlite");
            let failing = Store::open(&path).unwrap();
            rusqlite::Connection::open(&path).unwrap().execute_batch(
                "CREATE TRIGGER reject_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'rejected'); END;"
            ).unwrap();
            let original = std::mem::replace(&mut state.store, failing);
            assert!(matches!(
                state.run_command(command()),
                Err(CommandError::Internal { .. })
            ));
            assert!(state.model.pending_request("q1").is_some());
            assert!(steers.lock().unwrap().is_empty());
            assert!(active.responses.lock().unwrap().is_empty());
            let turn = state.turns.remove("t").unwrap();
            state.thread_ops.insert("t".into(), Vec::new());
            assert!(matches!(
                state.run_command(command()),
                Err(CommandError::Internal { .. })
            ));
            assert!(state.thread_ops.remove("t").unwrap().is_empty());
            state.turns.insert("t".into(), turn);
            state.store = original;
        }
        harness
            .engine
            .dispatch(Command::RequestRespond {
                thread_id: "t".into(),
                request_id: "q1".into(),
                response: RequestResponse::Answers { answers },
                answer_attachments: vec![vec![], vec![image.clone()]],
            })
            .unwrap();
        assert_eq!(
            *active.responses.lock().unwrap(),
            vec![(
                "q1".into(),
                RequestResponse::Answers {
                    answers: vec![
                        "Green".into(),
                        if native {
                            "Match this".into()
                        } else {
                            format!("Match this\n\n[Image #1 \"sample.png\" is saved at: {path}]")
                        }
                    ]
                }
            )]
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"png");
        assert_eq!(active.requests.lock().unwrap().len(), 1);
        assert_eq!(steers.lock().unwrap().len(), usize::from(native));
        let item = harness.engine.thread_item("t", "q1").unwrap().unwrap();
        let ItemContent::Questions {
            answers,
            answer_attachments,
            ..
        } = item.content
        else {
            panic!("expected questions");
        };
        assert_eq!(answers.unwrap(), ["Green", "Match this"]);
        assert_eq!(answer_attachments, vec![vec![], vec![image]]);
        harness
            .engine
            .dispatch(Command::ThreadDelete {
                thread_id: "t".into(),
            })
            .unwrap();
        assert!(!std::path::Path::new(&path).exists());
    }
}

#[test]
fn a_question_left_open_by_a_crash_is_answered_in_a_message() {
    check_crash_answer(false);
    check_crash_answer(true);
}
fn check_crash_answer(deferred: bool) {
    let dir = scratch_dir(if deferred {
        "crash-deferred"
    } else {
        "crash-question"
    });
    let database = dir.join("state.sqlite");
    let asked = vec![ProviderOutput::RequestOpened {
        request_id: "q1".into(),
        content: ItemContent::Questions {
            questions: vec![
                hoshi_core::Question {
                    header: String::new(),
                    question: "First?".into(),
                    options: Vec::new(),
                    multi_select: false,
                },
                hoshi_core::Question {
                    header: "Color".into(),
                    question: "Which color?".into(),
                    options: Vec::new(),
                    multi_select: false,
                },
            ],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    }];
    let harness = Harness::new(
        "crash-question",
        dir,
        Store::open(&database).unwrap(),
        asked,
    );
    harness.send("t", "m1", "paint it");
    harness.wait_for(|event| match event {
        Event::ThreadStatusSet { .. } => Some(()),
        _ => None,
    });
    drop(harness);

    let (sender, events) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Event(envelope) = notification {
            let _ = sender.send(envelope.event);
        }
    });
    let data_dir = scratch_dir(if deferred {
        "crash-deferred-reopened"
    } else {
        "crash-question-reopened"
    });
    let engine = Engine::from_store(Store::open(&database).unwrap(), &data_dir, notify).unwrap();
    let again = adapter(None);
    engine.set_adapter(Some(again.clone()));
    assert_eq!(engine.snapshot().pending_requests.len(), 1);
    assert_eq!(engine.snapshot().threads[0].status, ThreadStatus::Idle);

    let op = deferred.then(|| lock(&engine.state).begin_op("t", &[]).unwrap());
    let first = engine.save_image("first.png", "image/png", "YWJj").unwrap();
    let image = engine
        .save_image("sample.png", "image/png", "cG5n")
        .unwrap();
    engine
        .dispatch(Command::RequestRespond {
            thread_id: "t".into(),
            request_id: "q1".into(),
            response: RequestResponse::Answers {
                answers: vec![
                    "[Image #1]".into(),
                    "Blue [Image #1] and [Image #2]\n```\n[Image #1]\n```".into(),
                ],
            },
            answer_attachments: vec![vec![first.clone()], vec![image.clone()]],
        })
        .unwrap();
    if let Some(op) = op {
        let mut state = lock(&engine.state);
        assert_eq!(
            state.queued["t"][0].attachments,
            [first.clone(), image.clone()]
        );
        assert!(again.requests.lock().unwrap().is_empty());
        state.end_op(op, None).unwrap();
    }
    events
        .iter()
        .find(|event| matches!(event, Event::TurnStarted { .. }))
        .unwrap();

    assert!(engine.snapshot().pending_requests.is_empty());
    let sent = again.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].attachments.len(), 2);
    assert_eq!(sent[0].attachments[0].attachment, first);
    assert_eq!(sent[0].attachments[1].attachment, image);
    assert_eq!(
        sent[0].prompt,
        "First?\n[Image #1]\n\nWhich color?\nBlue [Image #2] and `[Image #2]`\n```\n[Image #1]\n```"
    );
}

#[test]
fn a_whole_transcript_leaves_diffs_to_their_item() {
    let change = ToolDetail::FileChange {
        path: "/repo/a.txt".into(),
        additions: 1,
        deletions: 0,
        diff: Some("@@ -0,0 +1,1 @@\n+a".into()),
    };
    let script = vec![
        ProviderOutput::ToolCallStarted {
            item_id: "edit".into(),
            name: "Write".into(),
            input: "{}".into(),
        },
        ProviderOutput::ToolCallCompleted {
            item_id: "edit".into(),
            output: "written".into(),
            is_error: false,
            detail: Some(change.clone()),
        },
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    ];
    let harness = Harness::in_memory("diffs", script);
    harness.send("t", "m1", "write a");
    harness.wait_for_turn_end();

    let detail_of = |item: &ThreadItem| match &item.content {
        ItemContent::ToolCall { detail, .. } => detail.clone(),
        _ => None,
    };
    let items = harness.engine.transcript("t", None).unwrap().items;
    let listed = items.iter().find(|item| item.id == "edit").unwrap();
    assert_eq!(detail_of(listed), Some(change.summary()));
    let whole = harness.engine.thread_item("t", "edit").unwrap().unwrap();
    assert_eq!(detail_of(&whole), Some(change));
}

fn adapter(steers: Option<Arc<Mutex<Vec<String>>>>) -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: Vec::new(),
        title: None,
        responses: Arc::default(),
        steers,
        finishers: Mutex::default(),
    })
}

fn finish(adapter: &FakeAdapter, turn: usize, outcome: TurnOutcome) {
    let finisher = adapter.finishers.lock().unwrap()[turn].clone();
    finisher.send(outcome).unwrap();
}

#[test]
fn a_message_to_a_working_thread_joins_its_turn() {
    let harness = Harness::in_memory("steer", Vec::new());
    let steers = Arc::<Mutex<Vec<String>>>::default();
    let adapter = adapter(Some(steers.clone()));
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");

    assert_eq!(*steers.lock().unwrap(), ["m2"]);
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_message_too_late_for_its_turn_starts_the_next_one() {
    let harness = Harness::in_memory("late-message", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);

    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m2" => Some(()),
        _ => None,
    });

    assert_eq!(harness.thread("t").active_turn_id.as_deref(), Some("m2"));
    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].prompt, "also this");
}

fn stop(harness: &Harness) {
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    // Waits for the engine to finish reacting.
    harness.thread("t");
}

fn queue_of(harness: &Harness) -> Vec<(String, bool, hoshi_core::MessageSender)> {
    harness
        .engine
        .thread_queue("t")
        .messages
        .into_iter()
        .map(|entry| (entry.message_id, entry.held, entry.sender))
        .collect()
}

/// The next turn to start, within ten seconds.
fn turn_started(harness: &Harness) -> String {
    let turn_id = next_turn_start(&harness.events).expect("a turn to start");
    harness.thread("t");
    turn_id
}

/// What comes in `events`, until nothing does for a while.
fn arriving(events: &Receiver<Event>) -> impl Iterator<Item = Event> {
    std::iter::from_fn(|| events.recv_timeout(Duration::from_secs(10)).ok())
}

fn next_turn_start(events: &Receiver<Event>) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        if let Event::TurnStarted { turn_id, .. } = events.recv_timeout(left).ok()? {
            return Some(turn_id);
        }
    }
}

#[test]
fn a_message_queued_before_a_stop_waits_for_the_user_s_next_one() {
    let harness = Harness::in_memory("stopped-queue", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");

    stop(&harness);

    assert_eq!(harness.thread("t").active_turn_id, None);
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
    assert_eq!(
        queue_of(&harness),
        [("m2".to_owned(), true, hoshi_core::MessageSender::User)]
    );
    assert!(harness.engine.thread_queue("t").can_resume);

    harness.send("t", "m3", "and this");
    assert_eq!(turn_started(&harness), "m3");
    assert!(!queue_of(&harness)[0].1);
    finish(&adapter, 1, TurnOutcome::Completed);
    assert_eq!(turn_started(&harness), "m2");
    assert_eq!(prompts(&adapter), ["long task", "and this", "also this"]);
}

#[test]
fn a_message_sent_while_a_turn_stops_goes_first_and_the_held_ones_follow() {
    let harness = Harness::in_memory("stopping-queue", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    assert!(lock(&harness.engine.state).hold_for_stop("t"));
    assert!(queue_of(&harness)[0].1);

    harness.send("t", "m3", "and this");
    assert_eq!(
        queue_of(&harness)
            .into_iter()
            .map(|(id, held, _)| (id, held))
            .collect::<Vec<_>>(),
        [("m3".to_owned(), false), ("m2".to_owned(), false)]
    );
    finish(&adapter, 0, TurnOutcome::Interrupted);
    harness.wait_for_turn_end();
    assert_eq!(turn_started(&harness), "m3");
    finish(&adapter, 1, TurnOutcome::Completed);
    assert_eq!(turn_started(&harness), "m2");
}

#[test]
fn resuming_a_stopped_thread_tells_its_agent_to_continue_then_sends_its_queue() {
    let harness = Harness::in_memory("resume-stopped", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    stop(&harness);

    harness.engine.resume_thread("t").unwrap();

    turn_started(&harness);
    assert!(!harness.engine.thread_queue("t").can_resume);
    finish(&adapter, 1, TurnOutcome::Completed);
    assert_eq!(turn_started(&harness), "m2");
    assert_eq!(
        prompts(&adapter),
        ["long task", recovery::LIMIT_RESET_PROMPT, "also this"]
    );
}

#[test]
fn resuming_a_thread_that_only_holds_its_queue_just_sends_it() {
    let harness = Harness::in_memory("resume-held", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    let failure = TurnOutcome::Failed {
        reason: TurnFailure::ProcessExited {
            detail: "exit 1".into(),
        },
    };
    finish(&adapter, 0, failure);
    harness.wait_for_turn_end();
    harness.thread("t");
    assert!(harness.engine.thread_queue("t").can_resume);

    harness.engine.resume_thread("t").unwrap();

    assert_eq!(turn_started(&harness), "m2");
    assert_eq!(prompts(&adapter), ["long task", "also this"]);
}

#[test]
fn a_queued_message_is_sent_now_only_while_the_thread_is_stopped() {
    let harness = Harness::in_memory("send-now", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    harness.send("t", "m3", "and this");
    assert_eq!(
        harness.engine.send_queued_now("t", "m3"),
        Err(CommandError::ThreadBusy {
            thread_id: "t".into()
        })
    );
    stop(&harness);
    assert_eq!(
        harness.engine.send_queued_now("t", "m9"),
        Err(CommandError::QueuedMessageNotFound {
            thread_id: "t".into(),
            message_id: "m9".into(),
        })
    );

    harness.engine.send_queued_now("t", "m3").unwrap();

    assert_eq!(turn_started(&harness), "m3");
    assert_eq!(
        queue_of(&harness),
        [("m2".to_owned(), false, hoshi_core::MessageSender::User)]
    );
    finish(&adapter, 1, TurnOutcome::Completed);
    assert_eq!(turn_started(&harness), "m2");
}

#[test]
fn removed_queued_messages_never_go_and_show_unread() {
    let harness = Harness::in_memory("remove-queued", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    harness.send("t", "m2", "also this");
    harness.send("t", "m3", "and this");
    harness.send("t", "m4", "and that");
    stop(&harness);

    harness.engine.remove_queued_message("t", "m3").unwrap();
    assert_eq!(
        queue_of(&harness)
            .into_iter()
            .map(|(id, ..)| id)
            .collect::<Vec<_>>(),
        ["m2", "m4"]
    );
    harness.engine.clear_queue("t").unwrap();

    assert!(queue_of(&harness).is_empty());
    let items = harness.engine.transcript("t", None).unwrap().items;
    let dropped: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item.content, ItemContent::UserMessage { dropped: true, .. }))
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(dropped, ["m2", "m3", "m4"]);
    harness.send("t", "m5", "something else");
    turn_started(&harness);
    finish(&adapter, 1, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    harness.thread("t");
    assert_eq!(prompts(&adapter), ["long task", "something else"]);
}

#[test]
fn a_stopped_thread_hears_nothing_more_from_its_tasks_and_keeps_its_queue_held() {
    let harness = Harness::in_memory("stopped-news", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let first = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let second = delegate(&harness, serde_json::json!({ "task": "count the lines" }));
    let first = first["taskId"].as_str().unwrap().to_owned();
    let second = second["taskId"].as_str().unwrap().to_owned();
    harness.send("t", "m2", "also this");
    child_turn_ends(&harness, &adapter, 1);
    let answer = queue_of(&harness)[1].clone();
    assert_eq!(answer.2, hoshi_core::MessageSender::Hoshi);

    stop(&harness);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    harness.thread("t");

    assert!(harness.thread(&second).task_cancelled);
    assert!(!harness.thread(&first).task_cancelled);
    assert_eq!(harness.thread("t").active_turn_id, None);
    assert_eq!(adapter.requests.lock().unwrap().len(), 3);
    assert_eq!(
        queue_of(&harness),
        [
            ("m2".to_owned(), true, hoshi_core::MessageSender::User),
            (answer.0, true, hoshi_core::MessageSender::Hoshi),
        ]
    );
}

#[test]
fn a_turn_the_user_stopped_never_lets_hoshi_s_held_news_go() {
    let harness = Harness::in_memory("stopped-completes", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    delegate(&harness, serde_json::json!({ "task": "count the files" }));
    child_turn_ends(&harness, &adapter, 1);
    assert_eq!(queue_of(&harness).len(), 1);
    {
        let mut state = lock(&harness.engine.state);
        assert!(state.hold_for_stop("t"));
        state.receive(
            "t",
            "m1",
            ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
        );
    }

    assert_eq!(harness.thread("t").active_turn_id, None);
    assert!(queue_of(&harness)[0].1);
    assert_eq!(adapter.requests.lock().unwrap().len(), 2);
}

#[test]
fn stopping_a_usage_limited_thread_turns_its_resumption_off() {
    let harness = Harness::in_memory("stop-limited", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.engine.set_resume_after_usage_limit(true);
    harness.send("t", "m1", "long task");
    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
    );
    let reset = Utc::now() + chrono::Duration::hours(1);
    let reset_ms = reset.timestamp_millis() as u64;
    finish(&adapter, 0, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    lock(&harness.engine.state).resume_limited_threads(reset_ms - 1);
    assert!(harness.engine.usage_limit_resume("t").is_some());

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    assert_eq!(harness.engine.usage_limit_resume("t"), None);
    lock(&harness.engine.state).resume_limited_threads(reset_ms);
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
    assert!(harness.engine.thread_queue("t").can_resume);
    harness.engine.resume_thread("t").unwrap();
    turn_started(&harness);
    assert_eq!(prompts(&adapter)[1], recovery::LIMIT_RESET_PROMPT);
}

#[test]
fn subagents_a_usage_limit_cut_short_are_resumed_by_their_id_once_it_resets() {
    let harness = Harness::in_memory("limit-subagents", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.engine.set_resume_after_usage_limit(true);
    harness.send("t", "m1", "review the branch");
    let subagent = |resume_id: &str| hoshi_core::ToolDetail::Subagent {
        model: "claude-fable-5-2".into(),
        effort: None,
        resume_id: Some(resume_id.into()),
    };
    let receive = |output| lock(&harness.engine.state).receive("t", "m1", output);
    receive(ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    });
    for (call, description) in [
        ("toolu_1", "Review the branch"),
        ("toolu_2", "Check the docs"),
    ] {
        receive(ProviderOutput::ToolCallStarted {
            item_id: call.into(),
            name: "Agent".into(),
            input: serde_json::json!({ "description": description }).to_string(),
        });
    }
    receive(ProviderOutput::ToolCallCompleted {
        item_id: "toolu_1".into(),
        output: "You've hit your limit".into(),
        is_error: true,
        detail: Some(subagent("a1")),
    });
    receive(ProviderOutput::ToolCallCompleted {
        item_id: "toolu_2".into(),
        output: "Overloaded".into(),
        is_error: true,
        detail: Some(subagent("a2")),
    });
    receive(ProviderOutput::ToolCallCompleted {
        item_id: "toolu_2".into(),
        output: "Docs are fine".into(),
        is_error: false,
        detail: Some(subagent("a2")),
    });
    let reset = Utc::now() + chrono::Duration::hours(1);
    finish(&adapter, 0, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();

    lock(&harness.engine.state).resume_limited_threads(reset.timestamp_millis() as u64);
    let resumed = turn_started(&harness);
    assert_eq!(
        prompts(&adapter)[1],
        format!(
            "{}\n- subagent: Review the branch (id a1), resume it as a1\n\nUser message:\n{}",
            recovery::LIMIT_CUT_NOTE,
            recovery::LIMIT_RESET_PROMPT
        )
    );

    lock(&harness.engine.state).receive(
        "t",
        &resumed,
        ProviderOutput::ToolCallCompleted {
            item_id: "toolu_1".into(),
            output: "Two findings".into(),
            is_error: false,
            detail: Some(subagent("a1")),
        },
    );
    let reset = Utc::now() + chrono::Duration::hours(2);
    finish(&adapter, 1, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    lock(&harness.engine.state).resume_limited_threads(reset.timestamp_millis() as u64);
    turn_started(&harness);
    assert_eq!(
        prompts(&adapter)[2],
        recovery::LIMIT_RESET_PROMPT,
        "a subagent that went on to finish is no longer listed"
    );
}

#[test]
fn the_user_chooses_whether_a_limited_thread_resumes_whatever_the_setting() {
    let harness = Harness::in_memory("limit-choice", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        },
    );
    let reset = Utc::now() + chrono::Duration::hours(1);
    let reset_ms = reset.timestamp_millis() as u64;
    finish(&adapter, 0, usage_limited(&reset.to_rfc3339()));
    harness.wait_for_turn_end();
    assert_eq!(harness.engine.usage_limit_resume("t"), None);

    assert!(harness.engine.resume_at_usage_limit_reset("t"));
    assert!(harness.engine.usage_limit_resume("t").is_some());
    harness.engine.cancel_usage_limit_resume("t");
    assert_eq!(harness.engine.usage_limit_resume("t"), None);
    harness.engine.set_resume_after_usage_limit(true);
    lock(&harness.engine.state).resume_limited_threads(reset_ms);
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);

    harness.engine.set_resume_after_usage_limit(false);
    assert!(harness.engine.resume_at_usage_limit_reset("t"));
    lock(&harness.engine.state).resume_limited_threads(reset_ms);
    turn_started(&harness);
    assert_eq!(prompts(&adapter)[1], recovery::LIMIT_RESET_PROMPT);
    assert!(!harness.engine.resume_at_usage_limit_reset("t"));
}

#[test]
fn pull_request_news_kept_through_a_stop_waits_for_the_user() {
    let harness = Harness::in_memory("stopped-wake", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "long task");
    lock(&harness.engine.state).pending_wakes.insert(
        "t".into(),
        vec![Wake {
            update: hoshi_core::PullRequestUpdate::default(),
            text: "a check failed".into(),
        }],
    );

    stop(&harness);

    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
    assert!(!lock(&harness.engine.state).pending_wakes.is_empty());
    harness.send("t", "m2", "go on");
    assert_eq!(turn_started(&harness), "m2");
    finish(&adapter, 1, TurnOutcome::Completed);
    turn_started(&harness);
    assert_eq!(prompts(&adapter)[2], "a check failed");
}

#[test]
fn stopping_an_idle_thread_that_waits_for_nothing_is_refused() {
    let harness = Harness::in_memory("stop-idle", Vec::new());
    assert_eq!(
        harness.engine.dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        }),
        Err(CommandError::ThreadNotWorking {
            thread_id: "t".into()
        })
    );
}

fn delegate(harness: &Harness, arguments: serde_json::Value) -> serde_json::Value {
    lock(&harness.engine.state)
        .call_tool("t", "delegate_task", &arguments)
        .unwrap()
}

fn child_turn_ends(harness: &Harness, adapter: &FakeAdapter, turn: usize) {
    finish(adapter, turn, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    // Waits for the engine to finish reacting.
    harness.thread("t");
}

#[test]
fn a_delegated_task_runs_in_a_child_and_answers_into_the_running_turn() {
    let harness = Harness::in_memory("delegate", Vec::new());
    let steers = Arc::<Mutex<Vec<String>>>::default();
    let adapter = adapter(Some(steers.clone()));
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");

    let task = delegate(
        &harness,
        serde_json::json!({ "task": "count the files", "title": "Count" }),
    );

    let child = task["taskId"].as_str().unwrap().to_owned();
    let thread = harness.thread(&child);
    assert_eq!(thread.parent_thread_id.as_deref(), Some("t"));
    assert_eq!(thread.title, "Count");
    assert_eq!(
        adapter.requests.lock().unwrap()[1].prompt,
        "count the files"
    );
    assert!(task["next"].is_string());

    child_turn_ends(&harness, &adapter, 1);

    assert_eq!(steers.lock().unwrap().len(), 1);
    let items = harness.engine.transcript("t", None).unwrap().items;
    assert!(items.iter().any(|item| matches!(
        &item.content,
        ItemContent::UserMessage { task_result: Some(from), text, .. }
            if *from == child && text.contains("[completed]")
    )));
    assert!(harness.thread(&child).task_answered);
    assert!(lock(&harness.engine.state).pending_delegations().is_empty());
}

#[test]
fn a_delegated_task_wakes_its_parent_once_the_parent_rested() {
    let harness = Harness::in_memory("delegate-wake", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    delegate(&harness, serde_json::json!({ "task": "count the files" }));
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    child_turn_ends(&harness, &adapter, 1);

    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].prompt.starts_with("Delegated task"));
    assert!(harness.thread("t").active_turn_id.is_some());
}

#[test]
fn a_task_that_wakes_for_a_command_it_left_running_answers_again() {
    let harness = Harness::in_memory("delegate-woken", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "wait a minute" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    lock(&harness.engine.state).lingering.insert(
        child.clone(),
        Lingering {
            process: 99,
            turn_id: "m1".into(),
            running: Box::new(KeptTurn(Arc::default())),
            background: Some(ThreadBackgroundTasks {
                thread_id: child.clone(),
                tasks: vec![dev_server()],
                waiting: false,
            }),
            owes_answer: true,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes: Modes {
                access: AccessMode::AcceptEdits,
                plan: false,
            },
            suggests: false,
            awaits_turn: false,
        },
    );

    child_turn_ends(&harness, &adapter, 1);
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let first = adapter.requests.lock().unwrap()[2].prompt.clone();
    assert!(first.starts_with("Delegated task"));
    assert!(first.contains(delegation::ANSWERS_AGAIN));
    assert!(harness.thread(&child).task_answered);
    finish(&adapter, 2, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    lock(&harness.engine.state).receive_from(&child, 99, ProviderOutput::Woke);
    assert!(!harness.thread(&child).task_answered);
    assert!(harness.engine.snapshot().pending_tasks.contains(&child));
    let state = &harness.engine.state;
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::AssistantMessage {
            item_id: "woken".into(),
            text: "The minute is up.".into(),
        },
    );
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    );
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].prompt.contains("The minute is up."));
    assert!(harness.thread(&child).task_answered);
}

#[test]
fn a_message_to_a_task_that_takes_in_its_agent_waking_answers_again() {
    let harness = Harness::in_memory("delegate-woken-joined", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "wait a minute" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    child_turn_ends(&harness, &adapter, 1);
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    finish(&adapter, 2, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert!(harness.thread(&child).task_answered);
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        ..KeptProcess::default()
    });
    lock(&harness.engine.state).lingering.insert(
        child.clone(),
        Lingering {
            process: 99,
            turn_id: "m1".into(),
            running: Box::new(KeptTurn(process.clone())),
            background: Some(ThreadBackgroundTasks {
                thread_id: child.clone(),
                tasks: vec![dev_server()],
                waiting: true,
            }),
            owes_answer: true,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes: Modes {
                access: AccessMode::AcceptEdits,
                plan: false,
            },
            suggests: false,
            awaits_turn: false,
        },
    );

    harness.send(&child, "m-join", "is the minute up?");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m-join" => Some(()),
        _ => None,
    });
    assert_eq!(*process.continued.lock().unwrap(), ["is the minute up?"]);
    let state = &harness.engine.state;
    lock(state).receive_from(&child, 99, ProviderOutput::Woke);
    assert!(!harness.thread(&child).task_answered);
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::AssistantMessage {
            item_id: "woken".into(),
            text: "The minute is up.".into(),
        },
    );
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    );
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let requests = adapter.requests.lock().unwrap();
    assert!(
        requests
            .last()
            .unwrap()
            .prompt
            .contains("The minute is up.")
    );
    assert!(harness.thread(&child).task_answered);
}

/// Thread `t` delegated a task whose turn ended while its agent awaits a command in process
/// 99, holding back its answer.
fn task_awaits_a_command(name: &str) -> (Harness, Arc<FakeAdapter>, String) {
    let harness = Harness::in_memory(name, Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "run the tests" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    lock(&harness.engine.state).lingering.insert(
        child.clone(),
        Lingering {
            process: 99,
            turn_id: "m1".into(),
            running: Box::new(KeptTurn(Arc::default())),
            background: Some(ThreadBackgroundTasks {
                thread_id: child.clone(),
                tasks: vec![BackgroundTask {
                    task_id: "b1".into(),
                    tool_call_id: None,
                    description: "Run the tests".into(),
                    started_at: 0,
                }],
                waiting: true,
            }),
            owes_answer: true,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes: Modes {
                access: AccessMode::AcceptEdits,
                plan: false,
            },
            suggests: false,
            awaits_turn: false,
        },
    );
    child_turn_ends(&harness, &adapter, 1);
    (harness, adapter, child)
}

#[test]
fn a_task_that_awaits_its_commands_answers_once_it_wakes_for_them() {
    let (harness, adapter, child) = task_awaits_a_command("delegate-awaits");
    assert_eq!(adapter.requests.lock().unwrap().len(), 2);
    assert!(!harness.thread(&child).task_answered);
    assert!(harness.engine.snapshot().pending_tasks.contains(&child));
    let status = lock(&harness.engine.state)
        .call_tool("t", "task_status", &serde_json::json!({ "taskId": child }))
        .unwrap();
    assert_eq!(status["status"], "running");
    assert!(status.get("answer").is_none(), "{status}");

    let state = &harness.engine.state;
    lock(state).receive_from(&child, 99, ProviderOutput::Woke);
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::AssistantMessage {
            item_id: "woken".into(),
            text: "The tests pass.".into(),
        },
    );
    lock(state).receive_from(
        &child,
        99,
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    );
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].prompt.contains("The tests pass."));
    assert!(harness.thread(&child).task_answered);
}

#[test]
fn a_task_whose_process_ends_before_it_wakes_answers_as_stopped() {
    let (harness, adapter, child) = task_awaits_a_command("delegate-awaits-ends");
    let state = &harness.engine.state;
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
    lock(state).receive_from(&child, 99, ProviderOutput::ProcessEnded);

    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[2].prompt.contains("[stopped]"),
        "{}",
        requests[2].prompt
    );
    assert!(harness.thread(&child).task_answered);
}

/// Thread `t` delegated a task whose turn said `answer` and ended leaving a command
/// running in process 99, its answer owed to `t` when `owes_answer`.
fn task_left_a_command_running(
    name: &str,
    answer: &str,
    owes_answer: bool,
) -> (Harness, Arc<FakeAdapter>, String) {
    let harness = Harness::in_memory(name, Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "wait a minute" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    let process = lock(&harness.engine.state).turns[&child].process;
    lock(&harness.engine.state).receive_from(
        &child,
        process,
        ProviderOutput::AssistantMessage {
            item_id: "first".into(),
            text: answer.into(),
        },
    );
    lock(&harness.engine.state).lingering.insert(
        child.clone(),
        Lingering {
            process: 99,
            turn_id: "m1".into(),
            running: Box::new(KeptTurn(Arc::default())),
            background: None,
            owes_answer,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes: Modes {
                access: AccessMode::AcceptEdits,
                plan: false,
            },
            suggests: false,
            awaits_turn: false,
        },
    );
    child_turn_ends(&harness, &adapter, 1);
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    finish(&adapter, 2, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    (harness, adapter, child)
}

fn woken_turn_ends(harness: &Harness, child: &str) {
    let state = &harness.engine.state;
    lock(state).receive_from(child, 99, ProviderOutput::Woke);
    lock(state).receive_from(
        child,
        99,
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    );
    harness.wait_for_turn_end();
    harness.thread("t");
}

#[test]
fn a_task_that_wakes_without_saying_anything_new_leaves_its_parent_alone() {
    let (harness, adapter, child) =
        task_left_a_command_running("delegate-woken-silent", "Started the wait.", true);

    woken_turn_ends(&harness, &child);

    assert_eq!(adapter.requests.lock().unwrap().len(), 3);
    assert!(harness.thread(&child).task_answered);
    assert!(lock(&harness.engine.state).delegations.is_empty());
}

#[test]
fn a_task_woken_by_what_the_user_left_running_doesnt_answer_its_parent() {
    let (harness, adapter, child) =
        task_left_a_command_running("delegate-woken-user", "Started the tests.", false);

    lock(&harness.engine.state).receive_from(&child, 99, ProviderOutput::Woke);

    assert!(harness.thread(&child).task_answered);
    assert!(lock(&harness.engine.state).delegations.is_empty());
    assert_eq!(adapter.requests.lock().unwrap().len(), 3);
}

fn says(harness: &Harness, thread_id: &str, item_id: &str, text: &str) {
    let process = lock(&harness.engine.state).turns[thread_id].process;
    lock(&harness.engine.state).receive_from(
        thread_id,
        process,
        ProviderOutput::AssistantMessage {
            item_id: item_id.into(),
            text: text.into(),
        },
    );
}

/// Thread `t` delegated a task, which delegated one of its own; `t`'s turn ended.
fn task_with_a_task_of_its_own(name: &str) -> (Harness, Arc<FakeAdapter>, String, String) {
    let harness = Harness::in_memory(name, Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "delegate the wait" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    let own = lock(&harness.engine.state)
        .call_tool(
            &child,
            "delegate_task",
            &serde_json::json!({ "task": "wait" }),
        )
        .unwrap();
    let grandchild = own["taskId"].as_str().unwrap().to_owned();
    (harness, adapter, child, grandchild)
}

#[test]
fn adoption_refuses_an_answered_task_with_a_pending_descendant() {
    let (harness, adapter, child, _) = task_with_a_task_of_its_own("adopt-nested");
    child_turn_ends(&harness, &adapter, 1);
    assert!(harness.thread(&child).task_answered);
    let args = serde_json::json!({"taskId":child,"branch":"feature"});
    assert_eq!(
        task_branch::adopt(&Arc::downgrade(&harness.engine.state), "t", &args).unwrap_err(),
        "expected a finished task in its own worktree"
    );
}

#[test]
fn a_task_waiting_on_a_task_of_its_own_says_so_and_answers_again() {
    let (harness, adapter, child, grandchild) = task_with_a_task_of_its_own("delegate-nested");
    let turn_started = |event: Event| matches!(event, Event::TurnStarted { .. }).then_some(());

    says(&harness, &child, "first", "Started my task.");
    child_turn_ends(&harness, &adapter, 1);
    harness.wait_for(turn_started);
    let first = adapter.requests.lock().unwrap()[3].prompt.clone();
    assert!(first.contains("Started my task."));
    assert!(first.contains(delegation::ANSWERS_AGAIN));
    assert!(harness.thread(&child).task_answered);
    finish(&adapter, 3, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    says(&harness, &grandchild, "waited", "Waited.");
    child_turn_ends(&harness, &adapter, 2);
    harness.wait_for(turn_started);
    assert!(!harness.thread(&child).task_answered);
    assert!(
        adapter.requests.lock().unwrap()[4]
            .prompt
            .contains("Waited.")
    );

    says(&harness, &child, "second", "My task said: Waited.");
    child_turn_ends(&harness, &adapter, 4);
    harness.wait_for(turn_started);
    let last = adapter.requests.lock().unwrap()[5].prompt.clone();
    assert!(last.contains("My task said: Waited."));
    assert!(last.contains(delegation::ALL_ANSWERED));
    assert!(harness.thread(&child).task_answered);
}

#[test]
fn deleting_a_thread_deletes_the_tasks_it_delegated_however_deep() {
    let (harness, adapter, child, grandchild) =
        task_with_a_task_of_its_own("delegate-nested-delete");
    says(&harness, &child, "first", "Started my task.");
    child_turn_ends(&harness, &adapter, 1);

    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();

    let left: Vec<String> = harness
        .engine
        .snapshot()
        .threads
        .into_iter()
        .map(|thread| thread.id)
        .collect();
    assert!(!left.contains(&"t".to_owned()));
    assert!(!left.contains(&child));
    assert!(!left.contains(&grandchild));
    assert!(lock(&harness.engine.state).delegations.is_empty());
}

#[test]
fn cancelling_a_task_cancels_the_tasks_of_its_own() {
    let (harness, adapter, child, grandchild) =
        task_with_a_task_of_its_own("delegate-nested-cancel");
    says(&harness, &child, "first", "Started my task.");
    child_turn_ends(&harness, &adapter, 1);

    assert!(lock(&harness.engine.state).cancel_task(&child));

    assert!(harness.thread(&child).task_cancelled);
    assert!(harness.thread(&grandchild).task_cancelled);
    assert!(lock(&harness.engine.state).delegations.is_empty());
}

#[test]
fn stopping_a_thread_cancels_the_tasks_it_delegated_however_deep() {
    let (harness, adapter, child, grandchild) = task_with_a_task_of_its_own("delegate-nested-stop");
    harness.send("t", "m2", "keep going");

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    assert!(harness.thread(&child).task_cancelled);
    assert!(harness.thread(&grandchild).task_cancelled);
    assert!(lock(&harness.engine.state).delegations.is_empty());
    for _ in 0..3 {
        assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    }
    assert!(harness.engine.snapshot().pending_tasks.is_empty());
    assert_eq!(harness.thread("t").active_turn_id, None);
    assert_eq!(adapter.requests.lock().unwrap().len(), 4);
}

#[test]
fn stopping_a_resting_thread_cancels_its_tasks_however_deep_and_hears_nothing_from_them() {
    let (harness, adapter, child, grandchild) =
        task_with_a_task_of_its_own("delegate-resting-stop");
    assert_eq!(harness.thread("t").active_turn_id, None);

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    assert!(harness.thread(&child).task_cancelled);
    assert!(harness.thread(&grandchild).task_cancelled);
    assert!(lock(&harness.engine.state).delegations.is_empty());
    for _ in 0..2 {
        assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    }
    assert!(harness.engine.snapshot().pending_tasks.is_empty());
    assert_eq!(harness.thread("t").active_turn_id, None);
    assert_eq!(adapter.requests.lock().unwrap().len(), 3);
    let status = lock(&harness.engine.state)
        .call_tool("t", "task_status", &serde_json::json!({ "taskId": child }))
        .unwrap();
    assert_eq!(status["status"], "cancelled");
    assert_eq!(
        harness.engine.dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        }),
        Err(CommandError::ThreadNotWorking {
            thread_id: "t".into()
        })
    );
}

#[test]
fn the_turn_after_a_stop_hears_once_of_the_tasks_it_stopped() {
    let (harness, adapter, child, grandchild) = task_with_a_task_of_its_own("delegate-stop-note");
    let turn_started = |event: Event| matches!(event, Event::TurnStarted { .. }).then_some(());
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    for _ in 0..2 {
        harness.wait_for_turn_end();
    }

    harness.send("t", "m2", "what now");
    harness.wait_for(turn_started);
    let told = adapter.requests.lock().unwrap()[3].prompt.clone();
    assert_eq!(
        told,
        format!(
            "{}\n- task: delegate the wait (id {child})\n\nUser message:\nwhat now",
            recovery::STOPPED_TASKS_NOTE
        )
    );
    assert!(!told.contains(&grandchild));
    finish(&adapter, 3, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    harness.send("t", "m3", "and then");
    harness.wait_for(turn_started);
    assert_eq!(adapter.requests.lock().unwrap()[4].prompt, "and then");
}

#[test]
fn a_thread_with_tasks_still_running_is_not_archived() {
    let harness = Harness::in_memory("delegate-archive", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    let archive = || {
        harness.engine.dispatch(Command::ThreadArchive {
            thread_id: "t".into(),
            archived: true,
        })
    };

    assert!(matches!(archive(), Err(CommandError::TasksRunning { .. })));
    assert!(!harness.thread("t").archived);

    assert!(lock(&harness.engine.state).cancel_task(&child));
    archive().unwrap();
    assert!(harness.thread("t").archived);
}

fn set_modes(harness: &Harness, thread_id: &str, access_mode: AccessMode, plan_mode: bool) {
    harness
        .engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: thread_id.into(),
            access_mode,
            plan_mode,
        })
        .unwrap();
}

#[test]
fn an_agent_sends_no_work_to_a_thread_that_may_do_more_than_it() {
    let harness = Harness::in_memory("send-limit", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.create_thread("o", ThreadWorkspace::Local).unwrap();
    let send = |text: &str| {
        lock(&harness.engine.state).call_tool(
            "t",
            "thread_send",
            &serde_json::json!({ "threadId": "o", "message": text }),
        )
    };

    set_modes(&harness, "o", AccessMode::FullAccess, false);
    let refused = send("delete the build folder").unwrap_err();
    assert!(
        refused.contains("full access") && refused.contains("accept edits"),
        "{refused}"
    );
    assert!(refused.contains("Ask the user"), "{refused}");
    assert!(adapter.requests.lock().unwrap().is_empty());

    harness.send("o", "m1", "watch the logs");
    set_modes(&harness, "o", AccessMode::AcceptEdits, false);
    assert!(send("also this").unwrap_err().contains("full access"));
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert_eq!(send("now this").unwrap()["delivery"], "started");
    finish(&adapter, 1, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    harness.send("t", "m2", "hand it over");
    set_modes(&harness, "t", AccessMode::FullAccess, false);
    set_modes(&harness, "o", AccessMode::FullAccess, false);
    assert!(send("run it").unwrap_err().contains("full access"));
    finish(&adapter, 2, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    set_modes(&harness, "t", AccessMode::FullAccess, true);
    set_modes(&harness, "o", AccessMode::AcceptEdits, false);
    let planning = send("change it").unwrap_err();
    assert!(planning.contains("plan mode"), "{planning}");
    assert_eq!(adapter.requests.lock().unwrap().len(), 3);
}

fn plan_a_task(harness: &Harness, caller: &str) -> crate::delegation::Delegating {
    let mut state = lock(&harness.engine.state);
    let arguments = serde_json::json!({ "task": "count the files" });
    let asked = state.delegation_target(caller, &arguments).unwrap();
    let target = state.settle_target(asked.read());
    state.plan_delegation(caller, &arguments, &target).unwrap()
}

#[test]
fn a_task_does_not_start_under_a_caller_cancelled_while_it_was_planned() {
    let harness = Harness::in_memory("delegate-cancelled-caller", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "delegate the wait" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    let mut planned = plan_a_task(&harness, &child);

    let mut state = lock(&harness.engine.state);
    state.cancel_task(&child);
    let refused = state
        .finish_delegation(&child, &mut planned, None)
        .unwrap_err();
    drop(state);

    assert!(refused.contains("was not started"), "{refused}");
    assert_eq!(adapter.requests.lock().unwrap().len(), 2);
    assert_eq!(lock(&harness.engine.state).delegations.len(), 0);
}

#[test]
fn a_task_does_not_start_in_broader_modes_than_its_caller_has_by_then() {
    let harness = Harness::in_memory("delegate-narrowed-caller", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    set_modes(&harness, "t", AccessMode::FullAccess, false);
    let mut planned = plan_a_task(&harness, "t");
    let mut narrowed = plan_a_task(&harness, "t");
    set_modes(&harness, "t", AccessMode::Ask, false);

    let refused = lock(&harness.engine.state)
        .finish_delegation("t", &mut planned, None)
        .unwrap_err();
    assert!(refused.contains("narrowed"), "{refused}");
    set_modes(&harness, "t", AccessMode::AcceptEdits, true);
    let refused = lock(&harness.engine.state)
        .finish_delegation("t", &mut narrowed, None)
        .unwrap_err();
    assert!(refused.contains("narrowed"), "{refused}");

    assert_eq!(adapter.requests.lock().unwrap().len(), 1);
    assert!(lock(&harness.engine.state).delegations.is_empty());
}

#[test]
fn a_task_never_works_in_broader_modes_than_its_parent() {
    let harness = Harness::in_memory("delegate-limit", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    set_modes(&harness, "t", AccessMode::FullAccess, false);

    let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let child = harness.thread(task["taskId"].as_str().unwrap());
    assert_eq!(child.access_mode, AccessMode::AcceptEdits);
    assert!(!child.plan_mode);
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    set_modes(&harness, "t", AccessMode::FullAccess, true);
    harness.send("t", "m2", "plan the rest");
    let refused = lock(&harness.engine.state)
        .call_tool(
            "t",
            "delegate_task",
            &serde_json::json!({ "task": "edit it", "plan": false }),
        )
        .unwrap_err();
    assert!(refused.contains("plan mode"), "{refused}");
    let task = delegate(&harness, serde_json::json!({ "task": "read it" }));
    let planning = harness.thread(task["taskId"].as_str().unwrap());
    assert_eq!(planning.access_mode, AccessMode::FullAccess);
    assert!(planning.plan_mode);
}

#[test]
fn a_task_a_restart_cut_short_is_awaited_again_only_once_it_runs() {
    let harness = Harness::in_memory("delegate-restored", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    assert!(harness.engine.snapshot().pending_tasks.contains(&child));

    let restored = lock(&harness.engine.state).pending_delegations();
    lock(&harness.engine.state).delegations = restored;
    assert!(harness.engine.snapshot().pending_tasks.contains(&child));

    lock(&harness.engine.state).turns.remove(&child);
    assert!(harness.engine.snapshot().pending_tasks.is_empty());
    assert!(lock(&harness.engine.state).delegations.contains_key(&child));
}

#[test]
fn cancelling_a_task_that_answered_stops_the_commands_it_left_running() {
    let harness = Harness::in_memory("delegate-cancel-kept", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "wait a minute" }));
    let child = task["taskId"].as_str().unwrap().to_owned();
    let process = Arc::new(KeptProcess::default());
    lock(&harness.engine.state).lingering.insert(
        child.clone(),
        Lingering {
            process: 99,
            turn_id: "m1".into(),
            running: Box::new(KeptTurn(process.clone())),
            background: Some(ThreadBackgroundTasks {
                thread_id: child.clone(),
                tasks: vec![dev_server()],
                waiting: false,
            }),
            owes_answer: true,
            holds_answer: false,
            ended: false,
            heard_at: SystemTime::now(),
            modes: Modes {
                access: AccessMode::AcceptEdits,
                plan: false,
            },
            suggests: false,
            awaits_turn: false,
        },
    );
    child_turn_ends(&harness, &adapter, 1);

    assert!(lock(&harness.engine.state).cancel_task(&child));

    assert!(*process.closed.lock().unwrap());
    assert!(!lock(&harness.engine.state).lingering.contains_key(&child));
    lock(&harness.engine.state).receive_from(&child, 99, ProviderOutput::Woke);
    assert!(harness.thread(&child).task_answered);
    assert!(harness.thread(&child).task_cancelled);
}

#[test]
fn a_cancelled_task_never_answers_and_only_its_parent_reaches_it() {
    let harness = Harness::in_memory("delegate-cancel", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let task_id = serde_json::json!({ "taskId": task["taskId"] });

    let stranger = lock(&harness.engine.state).call_tool("p", "task_status", &task_id);
    assert!(stranger.is_err());
    let running = lock(&harness.engine.state)
        .call_tool("t", "task_status", &task_id)
        .unwrap();
    assert_eq!(running["status"], "running");

    let cancelled = lock(&harness.engine.state)
        .call_tool("t", "task_cancel", &task_id)
        .unwrap();
    assert_eq!(cancelled["status"], "cancel_requested");
    harness.wait_for_turn_end();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    assert_eq!(adapter.requests.lock().unwrap().len(), 2);
    assert_eq!(harness.thread("t").active_turn_id, None);
    let child = task["taskId"].as_str().unwrap();
    assert!(harness.thread(child).task_cancelled);
    assert!(lock(&harness.engine.state).pending_delegations().is_empty());
}

#[test]
fn the_user_cancels_a_task_waiting_on_its_plan_and_it_never_answers() {
    let harness = Harness::in_memory("delegate-plan-cancel", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    let child = planning_task(&harness, &adapter);

    harness.engine.cancel_task(&child);
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let told = adapter.requests.lock().unwrap()[2].prompt.clone();
    assert!(told.contains("[stopped]") && told.contains(delegation::STOPPED_BY_USER));
    assert!(told.contains(delegation::ALL_ANSWERED));

    harness.send(&child, "m5", "one more thing");
    child_turn_ends(&harness, &adapter, 3);

    assert!(harness.thread(&child).task_cancelled);
    assert!(harness.engine.snapshot().pending_tasks.is_empty());
    assert_eq!(adapter.requests.lock().unwrap().len(), 4);
}

#[test]
fn a_task_delegates_once_more_with_the_model_effort_and_mode_it_was_given() {
    let harness = Harness::in_memory("delegate-nested-settings", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");

    let task = delegate(
        &harness,
        serde_json::json!({ "task": "plan it", "model": "opus", "effort": "high", "plan": true }),
    );
    let child = task["taskId"].as_str().unwrap().to_owned();
    let thread = harness.thread(&child);
    assert_eq!(thread.model.as_deref(), Some("opus"));
    assert_eq!(thread.effort, Some(Effort::High));
    assert!(thread.plan_mode);

    let deeper = lock(&harness.engine.state)
        .call_tool(
            &child,
            "delegate_task",
            &serde_json::json!({ "task": "count" }),
        )
        .unwrap();
    let grandchild = deeper["taskId"].as_str().unwrap().to_owned();
    {
        let state = lock(&harness.engine.state);
        assert!(state.offers_tool("t", "watch_pull_request"));
        assert!(!state.offers_tool(&child, "watch_pull_request"));
        assert!(!state.offers_tool(&child, "unwatch_pull_request"));
    }
    assert_eq!(
        harness.thread(&grandchild).parent_thread_id.as_deref(),
        Some(child.as_str())
    );
    let too_deep = lock(&harness.engine.state).call_tool(
        &grandchild,
        "delegate_task",
        &serde_json::json!({ "task": "more" }),
    );
    assert!(too_deep.is_err());
    let wrong = lock(&harness.engine.state).call_tool(
        "t",
        "delegate_task",
        &serde_json::json!({ "task": "x", "effort": "huge" }),
    );
    assert!(wrong.is_err());

    let requests = adapter.requests.lock().unwrap();
    let told = |turn: usize| requests[turn].instructions.clone();
    assert!(told(0).is_some_and(|told| !told.contains(delegation::TASK_INSTRUCTIONS)));
    assert!(told(1).is_some_and(|told| told.contains(delegation::TASK_INSTRUCTIONS)));
    assert_eq!(told(2), None);
}

#[test]
fn a_task_runs_on_the_enabled_provider_it_names() {
    let harness = Harness::in_memory("delegate-provider", Vec::new());
    let (default, other) = (adapter(None), adapter(None));
    harness.engine.set_adapters(vec![
        default.clone(),
        Arc::new(OtherProvider(other.clone())),
    ]);
    harness.send("t", "m1", "split the work");
    let call = |arguments: serde_json::Value| {
        lock(&harness.engine.state).call_tool("t", "delegate_task", &arguments)
    };

    let unknown = call(serde_json::json!({ "task": "x", "provider": "gemini" })).unwrap_err();
    assert!(unknown.contains("claudeCode, copilot"), "{unknown}");
    let disabled = call(serde_json::json!({ "task": "x", "provider": "codex" })).unwrap_err();
    assert!(
        disabled.contains("codex is not an enabled provider"),
        "{disabled}"
    );
    let unread =
        call(serde_json::json!({ "task": "x", "provider": OTHER_PROVIDER, "model": "gpt" }));
    assert!(unread.unwrap_err().contains("can't be read"));

    let task =
        call(serde_json::json!({ "task": "review it", "provider": OTHER_PROVIDER })).unwrap();
    let child = harness.thread(task["taskId"].as_str().unwrap());
    assert_eq!(child.provider, OTHER_PROVIDER);
    assert_eq!(child.model, None);
    assert_eq!(default.requests.lock().unwrap().len(), 1);
    assert_eq!(other.requests.lock().unwrap()[0].prompt, "review it");
}

#[test]
fn turns_carry_how_the_agent_chooses_its_subagents_effort() {
    let harness = Harness::in_memory("subagent-effort", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "look it up");
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    harness.engine.set_subagent_effort(SubagentEffort::Thread);
    harness.send("t", "m2", "again");

    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests[0].subagent_effort, SubagentEffort::AgentDecides);
    assert_eq!(requests[1].subagent_effort, SubagentEffort::Thread);
}

/// A task whose plan the user sent back to planning, its turn over, and its parent at rest.
fn planning_task(harness: &Harness, adapter: &FakeAdapter) -> String {
    harness.send("t", "m1", "split the work");
    let task = delegate(
        harness,
        serde_json::json!({ "task": "plan the README", "plan": true }),
    );
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    let declined = Event::ItemAdded {
        item: ThreadItem {
            id: "plan1".into(),
            thread_id: child.clone(),
            created_at: "2026-11-08T10:00:00Z".into(),
            content: ItemContent::ProposedPlan {
                plan: "1. Sort the sections".into(),
                status: RequestStatus::Resolved,
                decision: Some(ApprovalDecision::Decline),
                feedback: None,
            },
        },
    };
    lock(&harness.engine.state)
        .commit(&[declined], "2026-11-08T10:00:00Z")
        .unwrap();
    child_turn_ends(harness, adapter, 1);
    child
}

#[test]
fn a_task_still_planning_tells_its_status_and_answers_as_is_when_the_user_says() {
    let harness = Harness::in_memory("delegate-plan-as-is", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    let child = planning_task(&harness, &adapter);

    let status = lock(&harness.engine.state)
        .call_tool("t", "task_status", &serde_json::json!({ "taskId": child }))
        .unwrap();
    assert_eq!(status["status"], "waiting_for_user");
    assert!(harness.engine.snapshot().pending_tasks.contains(&child));

    harness.engine.send_task_answer(&child);
    harness.thread("t");

    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].prompt.contains("1. Sort the sections"));
    assert!(harness.engine.snapshot().pending_tasks.is_empty());
}

#[test]
fn a_running_task_s_answer_is_not_sent_as_it_stands() {
    let harness = Harness::in_memory("delegate-answer-running", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
    let child = task["taskId"].as_str().unwrap().to_owned();

    harness.engine.send_task_answer(&child);

    assert!(harness.engine.snapshot().pending_tasks.contains(&child));
}

#[test]
fn a_task_whose_plan_the_user_sent_back_answers_only_once_it_ends_otherwise() {
    let harness = Harness::in_memory("delegate-plan", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let task = delegate(
        &harness,
        serde_json::json!({ "task": "plan the README", "plan": true }),
    );
    let child = task["taskId"].as_str().unwrap().to_owned();
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    let declined = Event::ItemAdded {
        item: ThreadItem {
            id: "plan1".into(),
            thread_id: child.clone(),
            created_at: "2026-11-08T10:00:00Z".into(),
            content: ItemContent::ProposedPlan {
                plan: "1. Sort the sections".into(),
                status: RequestStatus::Resolved,
                decision: Some(ApprovalDecision::Decline),
                feedback: None,
            },
        },
    };
    lock(&harness.engine.state)
        .commit(&[declined], "2026-11-08T10:00:00Z")
        .unwrap();

    child_turn_ends(&harness, &adapter, 1);
    assert_eq!(adapter.requests.lock().unwrap().len(), 2);

    harness.send(&child, "m5", "keep it as it is");
    child_turn_ends(&harness, &adapter, 2);

    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].prompt.starts_with("Delegated task"));
    assert!(requests[3].prompt.contains("1. Sort the sections"));
}

#[test]
fn a_task_a_restart_cut_short_answers_once_the_user_has_it_finish() {
    let store_dir = scratch_dir("delegate-restart-store");
    let database = store_dir.join("state.sqlite");
    let first = adapter(None);
    let child = {
        let harness = Harness::new(
            "delegate-restart",
            scratch_dir("delegate-restart"),
            Store::open(&database).unwrap(),
            Vec::new(),
        );
        harness.engine.set_adapter(Some(first.clone()));
        harness.send("t", "m1", "split the work");
        let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
        finish(&first, 0, TurnOutcome::Completed);
        harness.wait_for_turn_end();
        task["taskId"].as_str().unwrap().to_owned()
    };

    let (sender, events) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Event(envelope) = notification {
            let _ = sender.send(envelope.event);
        }
    });
    let data_dir = scratch_dir("delegate-restart-again");
    let engine = Engine::from_store(Store::open(&database).unwrap(), &data_dir, notify).unwrap();
    let again = adapter(None);
    engine.set_adapter(Some(again.clone()));
    let harness = Harness {
        engine,
        adapter: again.clone(),
        events,
        startups: mpsc::channel().1,
        backgrounds: mpsc::channel().1,
        suggestions: mpsc::channel().1,
        root: String::new(),
        data_dir,
    };
    assert_eq!(harness.thread(&child).active_turn_id, None);

    harness.send(&child, "m9", "go on");
    finish(&again, 0, TurnOutcome::Completed);
    harness.wait_for(|event| match event {
        Event::TurnCompleted { turn_id, .. } if turn_id == "m9" => Some(()),
        _ => None,
    });
    harness.thread("t");

    let requests = again.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].prompt.starts_with("Delegated task"));
    drop(first);
}

#[test]
fn rejects_a_folder_that_does_not_exist() {
    let harness = Harness::in_memory("missing", Vec::new());
    let missing = std::env::temp_dir().join("hoshi-definitely-missing-folder");

    let error = harness
        .engine
        .dispatch(Command::ProjectCreate {
            project_id: "q".into(),
            title: "q".into(),
            workspace_root: missing.to_string_lossy().into_owned(),
        })
        .unwrap_err();

    assert!(matches!(error, CommandError::WorkspaceRootNotFound { .. }));
}

#[test]
fn a_new_worktree_runs_its_project_s_setup_before_the_held_message() {
    let repo = git::tests::temp_repository("engine-setup");
    let harness = Harness::new(
        "setup",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    let marker = if cfg!(windows) {
        "Set-Content -Path ready.txt -Value ok"
    } else {
        "echo ok > ready.txt"
    };
    harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: Vec::new(),
                command: format!("  {marker}  "),
                wait: true,
            }),
        })
        .unwrap();
    harness
        .create_thread("s1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    harness.send("s1234567-rest", "m1", "go");

    harness.wait_for_turn_end();
    let worktree = harness.thread("s1234567-rest").worktree_path.unwrap();
    assert!(Path::new(&worktree).join("ready.txt").is_file());
    let runs = harness.engine.worktree_setups();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, hoshi_core::WorktreeSetupStatus::Succeeded);
    assert_eq!(runs[0].held_messages, 0);
    assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_failed_setup_keeps_the_message_until_the_user_sends_it_anyway() {
    let repo = git::tests::temp_repository("engine-setup-failed");
    let harness = Harness::new(
        "setup-failed",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: Vec::new(),
                command: "exit 3".into(),
                wait: true,
            }),
        })
        .unwrap();
    harness
        .create_thread("f1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    harness.send("f1234567-rest", "m1", "go");
    let deadline = Instant::now() + Duration::from_secs(30);
    let failed = loop {
        let runs = harness.engine.worktree_setups();
        if runs[0].status != hoshi_core::WorktreeSetupStatus::Running {
            break runs[0].clone();
        }
        assert!(Instant::now() < deadline, "the setup never ended");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(failed.status, hoshi_core::WorktreeSetupStatus::Failed);
    assert_eq!(failed.exit_code, Some(3));
    assert_eq!(failed.held_messages, 1);
    assert!(harness.adapter.requests.lock().unwrap().is_empty());

    harness.engine.skip_worktree_setup("f1234567-rest").unwrap();
    harness.wait_for_turn_end();
    assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
}

fn wait_for_setup_end(harness: &Harness) -> hoshi_core::WorktreeSetupRun {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let runs = harness.engine.worktree_setups();
        if let Some(run) = runs
            .into_iter()
            .find(|run| run.status != hoshi_core::WorktreeSetupStatus::Running)
        {
            return run;
        }
        assert!(Instant::now() < deadline, "the setup never ended");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_new_worktree_gets_the_project_s_files_before_its_command_runs() {
    let repo = git::tests::temp_repository("engine-setup-files");
    std::fs::write(repo.join(".env"), "KEY=1").unwrap();
    std::fs::create_dir_all(repo.join("secrets")).unwrap();
    std::fs::write(repo.join("secrets/a.env"), "a").unwrap();
    std::fs::write(repo.join("secrets/b.env"), "b").unwrap();
    std::fs::write(repo.join("secrets/notes.txt"), "n").unwrap();
    let harness = Harness::new(
        "setup-files",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    let check = if cfg!(windows) {
        "if (Test-Path secrets/b.env) { Copy-Item .env ready.txt } else { exit 4 }"
    } else {
        "test -f secrets/b.env && cp .env ready.txt"
    };
    harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: vec![
                    ".env".into(),
                    "secrets/*.env".into(),
                    "local.properties".into(),
                ],
                command: check.into(),
                wait: true,
            }),
        })
        .unwrap();
    harness
        .create_thread("c1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    harness.send("c1234567-rest", "m1", "go");

    harness.wait_for_turn_end();
    let worktree = PathBuf::from(harness.thread("c1234567-rest").worktree_path.unwrap());
    assert_eq!(
        std::fs::read_to_string(worktree.join("ready.txt"))
            .unwrap()
            .trim(),
        "KEY=1"
    );
    assert!(worktree.join("secrets/a.env").is_file());
    assert!(!worktree.join("secrets/notes.txt").exists());
    let run = wait_for_setup_end(&harness);
    assert_eq!(run.status, hoshi_core::WorktreeSetupStatus::Succeeded);
    assert_eq!(run.copied_files, 3);
    assert_eq!(run.missing_files, ["local.properties"]);
    assert!(run.failed_files.is_empty());
    assert!(run.terminal_id.is_some());
}

#[test]
fn a_setup_of_files_only_releases_the_held_message_once_copied() {
    let repo = git::tests::temp_repository("engine-setup-files-only");
    std::fs::write(repo.join(".env"), "KEY=1").unwrap();
    let harness = Harness::new(
        "setup-files-only",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: vec!["missing/*.env".into(), ".env".into()],
                command: " ".into(),
                wait: true,
            }),
        })
        .unwrap();
    harness
        .create_thread("o1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    harness.send("o1234567-rest", "m1", "go");

    harness.wait_for_turn_end();
    let worktree = PathBuf::from(harness.thread("o1234567-rest").worktree_path.unwrap());
    assert!(worktree.join(".env").is_file());
    let run = wait_for_setup_end(&harness);
    assert_eq!(run.status, hoshi_core::WorktreeSetupStatus::Succeeded);
    assert_eq!(run.terminal_id, None);
    assert_eq!(run.exit_code, None);
    assert_eq!(run.copied_files, 1);
    assert_eq!(run.missing_files, ["missing/*.env"]);
    assert_eq!(run.held_messages, 0);
    assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_setup_refuses_files_outside_the_project() {
    let repo = git::tests::temp_repository("engine-setup-escape");
    let harness = Harness::new(
        "setup-escape",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );

    let error = harness
        .engine
        .dispatch(Command::ProjectWorktreeSetupSet {
            project_id: "p".into(),
            setup: Some(hoshi_core::WorktreeSetup {
                files: vec![".env".into(), "../outside/.env".into()],
                command: String::new(),
                wait: false,
            }),
        })
        .unwrap_err();

    assert_eq!(
        error,
        CommandError::SetupFileInvalid {
            path: "../outside/.env".into()
        }
    );
    assert_eq!(harness.engine.snapshot().projects[0].worktree_setup, None);
}

#[test]
fn a_new_worktree_s_branch_keeps_its_base_and_takes_the_title_s_name() {
    let repo = git::tests::temp_repository("engine-branch-name");
    let harness = Harness::new(
        "branch-name",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness.engine.set_adapter(Some(Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: completed_turn(),
        title: Some("Fix the login bug".into()),
        responses: Arc::default(),
        steers: None,
        finishers: Mutex::default(),
    })));
    harness
        .create_thread("n1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    harness
        .create_thread("p1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let pushed = harness.thread("p1234567-rest");
    git::set_branch_config(&harness.root, "hoshi/p1234567", "remote", "origin").unwrap();
    assert_eq!(
        git::branch_config(&harness.root, "hoshi/n1234567", git::BASE_CONFIG).as_deref(),
        Some("main")
    );

    harness.send("n1234567-rest", "m1", "the login fails");
    let renamed = harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, branch } if thread_id == "n1234567-rest" => branch,
        _ => None,
    });
    harness.send("p1234567-rest", "m2", "the login fails");
    harness.wait_for(|event| match event {
        Event::ThreadTitleSet { thread_id, title }
            if thread_id == "p1234567-rest" && title == "Fix the login bug" =>
        {
            Some(())
        }
        _ => None,
    });

    assert_eq!(renamed, "hoshi/fix-the-login-bug");
    let worktree = harness.thread("n1234567-rest").worktree_path.unwrap();
    assert_eq!(
        git::branch_config(&worktree, "hoshi/fix-the-login-bug", git::BASE_CONFIG).as_deref(),
        Some("main")
    );
    let pushed_path = pushed.worktree_path.unwrap();
    thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        git::current_branch(&pushed_path).as_deref(),
        Some("hoshi/p1234567")
    );
    for path in [worktree, pushed_path] {
        let _ = git::remove_worktree(&harness.root, &path);
    }
}

#[test]
fn a_message_sent_after_compacting_waits_for_the_compaction_turn() {
    let mut script = completed_turn();
    script.insert(
        1,
        ProviderOutput::ContextUsage(ContextUsage {
            used_tokens: 250_000,
            max_tokens: Some(1_000_000),
            cache_ttl_secs: Some(3600),
            cache_expires_at: None,
        }),
    );
    let harness = Harness::in_memory("compact", script);

    harness
        .engine
        .compact_then_send("t", "m1", "carry on".into(), Vec::new())
        .unwrap();
    harness.wait_for_turn_end();
    harness.wait_for_turn_end();

    let prompts: Vec<_> = harness
        .adapter
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.prompt.clone())
        .collect();
    assert_eq!(prompts, ["/compact", "carry on"]);
    let usage = lock(&harness.engine.state).context_usages["t"];
    let now = Utc::now().timestamp_millis() as u64;
    let expires = usage.cache_expires_at.unwrap();
    assert!(expires > now + 3_500_000 && expires <= now + 3_600_000);
}

#[test]
fn clearing_context_usage_drops_it_from_state_store_and_notifications() {
    let (cleared_tx, cleared_rx) = mpsc::channel();
    let (ended_tx, ended_rx) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| match notification {
        Notification::ContextUsageCleared(thread_id) => {
            let _ = cleared_tx.send(thread_id);
        }
        Notification::Event(envelope) if matches!(envelope.event, Event::TurnCompleted { .. }) => {
            let _ = ended_tx.send(());
        }
        _ => {}
    });
    let dir = scratch_dir("clear-context-usage");
    let root = scratch_dir("clear-context-usage-root");
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &dir, notify).unwrap();
    engine.set_adapter(Some(Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: vec![
            ProviderOutput::SessionStarted {
                session_id: "s".into(),
            },
            ProviderOutput::ContextUsage(ContextUsage {
                used_tokens: 90_000,
                max_tokens: Some(1_000_000),
                cache_ttl_secs: None,
                cache_expires_at: None,
            }),
            ProviderOutput::ContextUsageCleared,
            ProviderOutput::CompactionFinished {
                id: None,
                before_tokens: None,
                after_tokens: None,
            },
            ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
        ],
        title: None,
        responses: Arc::new(Mutex::new(Vec::new())),
        steers: None,
        finishers: Mutex::new(Vec::new()),
    })));
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Project".into(),
            workspace_root: root.to_string_lossy().into_owned(),
        })
        .unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t".into(),
            project_id: Some("p".into()),
            title: String::new(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::DEFAULT_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::AcceptEdits,
            plan_mode: false,
        })
        .unwrap();
    engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "c1".into(),
            text: "/compact".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    ended_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    assert_eq!(cleared_rx.try_recv().ok().as_deref(), Some("t"));
    assert!(!lock(&engine.state).context_usages.contains_key("t"));
    assert!(engine.snapshot().context_usages.is_empty());
    assert!(
        lock(&engine.state)
            .store
            .snapshot()
            .unwrap()
            .context_usages
            .is_empty()
    );

    let stale_usage = ContextUsage {
        used_tokens: 12_000,
        max_tokens: Some(1_000_000),
        cache_ttl_secs: None,
        cache_expires_at: None,
    };
    lock(&engine.state)
        .context_usages
        .insert("t".into(), stale_usage);
    lock(&engine.state).clear_context_usage("t", "stale-turn");
    assert_eq!(
        lock(&engine.state).context_usages.get("t"),
        Some(&stale_usage)
    );
    assert!(cleared_rx.try_recv().is_err());
}

#[test]
fn between_turn_compaction_clears_usage_and_updates_transcript_item() {
    let (harness, process) = leave_process_waiting("between-turn-compaction");
    harness.send("t", "m2", "work");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(ProviderOutput::ContextUsage(ContextUsage {
        used_tokens: 80_000,
        max_tokens: Some(1_000_000),
        cache_ttl_secs: None,
        cache_expires_at: None,
    }));
    process.report(ProviderOutput::CompactionStarted {
        id: Some("c1".into()),
    });
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(lock(&harness.engine.state).context_usages.contains_key("t"));

    process.report(ProviderOutput::ContextUsageCleared);
    process.report(ProviderOutput::CompactionFinished {
        id: Some("c1".into()),
        before_tokens: None,
        after_tokens: None,
    });
    assert!(!lock(&harness.engine.state).context_usages.contains_key("t"));
    let item = harness
        .engine
        .transcript("t", None)
        .unwrap()
        .items
        .into_iter()
        .find(|item| item.id == "m2:compaction:c1")
        .expect("compaction item");
    assert!(matches!(
        item.content,
        ItemContent::Compaction {
            status: hoshi_core::CompactionStatus::Done,
            ..
        }
    ));
}

#[test]
fn compact_with_arguments_skips_pending_handoffs() {
    let harness = Harness::in_memory("compact-args-handoff", completed_turn());
    harness.send("t", "m1", "first");
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    harness
        .engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t2".into(),
            project_id: Some("p".into()),
            title: String::new(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::DEFAULT_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::AcceptEdits,
            plan_mode: false,
        })
        .unwrap();
    lock(&harness.engine.state)
        .model
        .apply(&Event::ContextHandoffsSet {
            thread_id: "t2".into(),
            handoffs: vec![hoshi_core::PendingHandoff::Fork { native: false }],
        });
    harness
        .engine
        .dispatch(Command::MessageSend {
            thread_id: "t2".into(),
            message_id: "c1".into(),
            text: "/compact keep plan".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    let requests = harness.adapter.requests.lock().unwrap();
    let last = requests.last().expect("compact request");
    assert_eq!(last.prompt, "/compact keep plan");
    drop(requests);
    assert!(
        !harness
            .engine
            .transcript("t2", None)
            .unwrap()
            .items
            .iter()
            .any(|item| matches!(item.content, ItemContent::ContextHandoff { .. }))
    );
    assert_eq!(
        harness.thread("t2").pending_handoffs,
        [hoshi_core::PendingHandoff::Fork { native: false }]
    );
}

fn large_cached_turn() -> Vec<ProviderOutput> {
    let mut script = completed_turn();
    script.insert(
        1,
        ProviderOutput::ContextUsage(ContextUsage {
            used_tokens: 250_000,
            max_tokens: Some(1_000_000),
            cache_ttl_secs: Some(3600),
            cache_expires_at: None,
        }),
    );
    script
}

fn prompts(adapter: &FakeAdapter) -> Vec<String> {
    adapter
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.prompt.clone())
        .collect()
}

#[test]
fn an_idle_thread_compacts_once_shortly_before_its_cache_expires() {
    let harness = Harness::in_memory("idle-compact", large_cached_turn());
    harness
        .engine
        .set_idle_compaction(IdleCompaction::BeforeCacheExpires);
    harness.send("t", "m1", "work");
    harness.wait_for_turn_end();

    let (at, expires) = {
        let state = lock(&harness.engine.state);
        (
            state.idle_compactions["t"],
            state.context_usages["t"].cache_expires_at.unwrap(),
        )
    };
    assert_eq!(at, expires - hoshi_core::IDLE_COMPACTION_LEAD_MS);
    lock(&harness.engine.state).compact_idle_threads(at - 1);
    assert_eq!(prompts(&harness.adapter), ["work"]);

    lock(&harness.engine.state).compact_idle_threads(at);
    harness.wait_for_turn_end();

    assert_eq!(prompts(&harness.adapter), ["work", "/compact"]);
    assert!(lock(&harness.engine.state).idle_compactions.is_empty());
}

#[test]
fn an_idle_thread_waits_for_the_user_once_its_cache_ran_out_or_it_moved_on() {
    let harness = Harness::in_memory("idle-compact-late", large_cached_turn());
    harness
        .engine
        .set_idle_compaction(IdleCompaction::BeforeCacheExpires);
    harness.send("t", "m1", "work");
    harness.wait_for_turn_end();
    let expires = lock(&harness.engine.state).context_usages["t"]
        .cache_expires_at
        .unwrap();

    lock(&harness.engine.state).compact_idle_threads(expires);
    harness.send("t", "m2", "more");
    harness.wait_for_turn_end();
    harness
        .engine
        .set_idle_compaction(IdleCompaction::WhenYouReturn);
    harness.send("t", "m3", "again");
    harness.wait_for_turn_end();

    assert_eq!(prompts(&harness.adapter), ["work", "more", "again"]);
    assert!(lock(&harness.engine.state).idle_compactions.is_empty());
}

#[test]
fn a_message_held_while_compacting_shows_and_can_be_taken_back() {
    let harness = Harness::in_memory("compact-held", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));

    harness
        .engine
        .compact_then_send("t", "m1", "carry on".into(), Vec::new())
        .unwrap();
    let held = harness.engine.snapshot().held_messages;
    let taken = harness.engine.take_held_message("t", false);
    let left = harness.engine.snapshot().held_messages;
    finish(&adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();

    assert_eq!(held.len(), 1);
    assert_eq!(held[0].text, "carry on");
    assert_eq!(taken.map(|message| message.message_id), Some("m1".into()));
    assert!(left.is_empty());
    let prompts: Vec<_> = adapter
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.prompt.clone())
        .collect();
    assert_eq!(prompts, ["/compact"]);
}

#[test]
fn sending_a_held_message_now_stops_the_compaction_it_waited_for() {
    let harness = Harness::in_memory("compact-skip", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness
        .engine
        .compact_then_send("t", "m1", "carry on".into(), Vec::new())
        .unwrap();

    harness.engine.send_held_message_now("t").unwrap();
    harness.wait_for_turn_end();
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert_eq!(harness.thread("t").active_turn_id.as_deref(), Some("m1"));
    assert!(harness.engine.snapshot().held_messages.is_empty());
}

#[test]
fn a_message_after_a_compaction_that_failed_at_once_is_still_sent() {
    let harness = Harness::in_memory("compact-failed", completed_turn());
    harness.engine.set_adapter(None);

    harness
        .engine
        .compact_then_send("t", "m1", "carry on".into(), Vec::new())
        .unwrap();

    let ids: Vec<_> = harness
        .engine
        .transcript("t", None)
        .unwrap()
        .items
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert!(ids.contains(&"m1".to_owned()));
    assert!(lock(&harness.engine.state).after_compaction.is_empty());
}

#[test]
fn a_watched_pull_request_wakes_its_thread_on_a_failing_check() {
    let harness = Harness::in_memory("pr-watch", completed_turn());
    let pull_request = hoshi_core::PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Work".into(),
        url: "https://github.com/o/r/pull/7".into(),
        author: Some("me".into()),
        head_branch: "hoshi/work".into(),
        head_sha: Some("abc1234".into()),
        base_branch: "main".into(),
        state: hoshi_core::PullRequestState::Open,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-07T12:00:00Z".into(),
    };
    let detail = |state: hoshi_core::ChecksState| hoshi_core::PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "id".into(),
        repository: "o/r".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: vec![hoshi_core::PullRequestCheck {
            name: "lint".into(),
            state,
            skipped: false,
            url: None,
        }],
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    };
    let call =
        |tool: &str| lock(&harness.engine.state).call_tool("t", tool, &serde_json::json!({}));
    assert!(call("watch_pull_request").is_err());
    lock(&harness.engine.state).pull_requests.record(
        "t",
        ForgeKind::Github,
        Ok(Some(pull_request.clone())),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );

    let watched = call("watch_pull_request").unwrap();
    assert_eq!(watched["number"], 7);
    assert!(harness.thread("t").watching_pull_request);
    let observe = |state: hoshi_core::ChecksState| {
        lock(&harness.engine.state).observe_watch(
            "t",
            ForgeKind::Github,
            &pull_request,
            &detail(state),
            Some("me".into()),
        );
    };
    observe(hoshi_core::ChecksState::Pending);
    let pushed = hoshi_core::PullRequest {
        head_sha: Some("def5678".into()),
        updated_at: now(),
        ..pull_request.clone()
    };
    {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.record(
            "t",
            ForgeKind::Github,
            Ok(Some(pushed.clone())),
            false,
            Instant::now(),
            chrono::Utc::now(),
        );
        let mut due_again = |checks| {
            state.watch_due("t");
            state.observe_watch("t", ForgeKind::Github, &pushed, &detail(checks), None);
            state.watch_due("t").is_some()
        };
        assert!(
            due_again(hoshi_core::ChecksState::Passing),
            "passing right after a push is read again, not told"
        );
        assert!(!due_again(hoshi_core::ChecksState::Pending));
    }
    observe(hoshi_core::ChecksState::Failing);

    let update = harness.wait_for(|event| match event {
        Event::ItemAdded { item } => match item.content {
            ItemContent::UserMessage {
                pull_request_update: Some(update),
                text,
                ..
            } => Some((update, text)),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(update.0.failed_checks, ["lint"]);
    assert!(update.1.contains("Checks failed on abc1234"));
    harness.wait_for_turn_end();
    let unwatched = call("unwatch_pull_request").unwrap();
    assert_eq!(unwatched["wasWatching"], true);
    assert!(!harness.thread("t").watching_pull_request);
}

/// Puts the project on `o/r`, with nothing to ask about it.
fn on_github(harness: &Harness) {
    lock(&harness.engine.state).forges.clear();
    git_in(&harness.root, &["init"]);
    let origin = "https://github.com/o/r.git";
    git_in(&harness.root, &["remote", "add", "origin", origin]);
    refresh_project_origin(&harness.engine.state, "p", false);
    assert!(lock(&harness.engine.state).repositories.contains_key("p"));
}

#[test]
fn a_comment_left_while_the_app_was_closed_wakes_the_watching_thread() {
    let dir = scratch_dir("pr-watch-restart");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "pr-watch-restart",
        dir,
        Store::open(&database).unwrap(),
        completed_turn(),
    );
    on_github(&harness);
    let pull_request = hoshi_core::PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Work".into(),
        url: "https://github.com/o/r/pull/7".into(),
        author: Some("me".into()),
        head_branch: "hoshi/work".into(),
        head_sha: Some("abc1234".into()),
        base_branch: "main".into(),
        state: hoshi_core::PullRequestState::Open,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-07T12:00:00Z".into(),
    };
    lock(&harness.engine.state).pull_requests.record(
        "t",
        ForgeKind::Github,
        Ok(Some(pull_request.clone())),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );
    lock(&harness.engine.state)
        .call_tool("t", "watch_pull_request", &serde_json::json!({}))
        .unwrap();
    drop(harness);

    let (sender, events) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Event(envelope) = notification {
            let _ = sender.send(envelope.event);
        }
    });
    let engine = Engine::from_store(
        Store::open(&database).unwrap(),
        &scratch_dir("pr-watch-restarted"),
        notify,
    )
    .unwrap();
    lock(&engine.state).forges.clear();
    let commented_at =
        (Utc::now() + chrono::Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let detail = hoshi_core::PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "id".into(),
        repository: "o/r".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: Vec::new(),
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: vec![hoshi_core::TimelineItem::Comment {
            id: String::new(),
            author: Some("reviewer".into()),
            body: "Please rename this.".into(),
            created_at: commented_at,
            url: "https://github.com/o/r/pull/7#c1".into(),
            mentions: Vec::new(),
        }],
    };

    lock(&engine.state).observe_watch(
        "t",
        ForgeKind::Github,
        &pull_request,
        &detail,
        Some("me".into()),
    );

    let update = arriving(&events)
        .find_map(|event| match event {
            Event::ItemAdded { item } => match item.content {
                ItemContent::UserMessage {
                    pull_request_update: Some(update),
                    ..
                } => Some(update),
                _ => None,
            },
            _ => None,
        })
        .expect("a wake for the comment");
    assert_eq!(update.comments, 1);
}

#[test]
fn a_check_that_failed_while_the_app_was_closed_wakes_the_watching_thread() {
    let dir = scratch_dir("pr-watch-checks-restart");
    let database = dir.join("state.sqlite");
    let harness = Harness::new(
        "pr-watch-checks-restart",
        dir,
        Store::open(&database).unwrap(),
        completed_turn(),
    );
    on_github(&harness);
    let pull_request = hoshi_core::PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Work".into(),
        url: "https://github.com/o/r/pull/7".into(),
        author: Some("me".into()),
        head_branch: "hoshi/work".into(),
        head_sha: Some("abc1234".into()),
        base_branch: "main".into(),
        state: hoshi_core::PullRequestState::Open,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-07T12:00:00Z".into(),
    };
    let detail = |state: hoshi_core::ChecksState| hoshi_core::PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "id".into(),
        repository: "o/r".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: vec![hoshi_core::PullRequestCheck {
            name: "lint".into(),
            state,
            skipped: false,
            url: None,
        }],
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    };
    lock(&harness.engine.state).pull_requests.record(
        "t",
        ForgeKind::Github,
        Ok(Some(pull_request.clone())),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );
    lock(&harness.engine.state)
        .call_tool("t", "watch_pull_request", &serde_json::json!({}))
        .unwrap();
    lock(&harness.engine.state).observe_watch(
        "t",
        ForgeKind::Github,
        &pull_request,
        &detail(hoshi_core::ChecksState::Pending),
        Some("me".into()),
    );
    drop(harness);

    let (sender, events) = mpsc::channel();
    let notify: Notify = Arc::new(move |notification| {
        if let Notification::Event(envelope) = notification {
            let _ = sender.send(envelope.event);
        }
    });
    let engine = Engine::from_store(
        Store::open(&database).unwrap(),
        &scratch_dir("pr-watch-checks-restarted"),
        notify,
    )
    .unwrap();
    lock(&engine.state).forges.clear();
    lock(&engine.state).observe_watch(
        "t",
        ForgeKind::Github,
        &pull_request,
        &detail(hoshi_core::ChecksState::Failing),
        Some("me".into()),
    );

    let update = arriving(&events)
        .find_map(|event| match event {
            Event::ItemAdded { item } => match item.content {
                ItemContent::UserMessage {
                    pull_request_update: Some(update),
                    ..
                } => Some(update),
                _ => None,
            },
            _ => None,
        })
        .expect("a wake for the failed check");
    assert_eq!(update.failed_checks, ["lint"]);
}

#[test]
fn an_agent_finds_messages_waits_for_and_reads_another_thread() {
    let harness = Harness::in_memory("thread-tools", completed_turn());
    harness.create_thread("o", ThreadWorkspace::Local).unwrap();
    let call = |tool: &str, arguments: serde_json::Value| {
        lock(&harness.engine.state).call_tool("t", tool, &arguments)
    };

    let listed = call("thread_list", serde_json::json!({})).unwrap();
    let ids: Vec<_> = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| thread["threadId"].as_str().unwrap().to_owned())
        .collect();
    assert!(ids.contains(&"o".to_owned()));
    assert!(
        call(
            "thread_send",
            serde_json::json!({ "threadId": "t", "message": "hi" })
        )
        .is_err()
    );
    let sent = call(
        "thread_send",
        serde_json::json!({ "threadId": "o", "message": "check the tests" }),
    )
    .unwrap();
    assert_eq!(sent["delivery"], "started");
    let state = Arc::downgrade(&harness.engine.state);
    let waited = thread_tools::wait_for_thread(
        &state,
        "t",
        &serde_json::json!({ "threadId": "o", "timeoutMs": 10_000 }),
    )
    .unwrap();
    let read = call("thread_read", serde_json::json!({ "threadId": "o" })).unwrap();

    assert_eq!(waited.get("timedOut"), None);
    assert_eq!(waited["lastAnswer"], "done");
    assert_eq!(read.get("archived"), None);
    assert_eq!(read.get("earlierMessages"), None);
    let roles: Vec<_> = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap(),
                message["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(roles, [("user", "check the tests"), ("assistant", "done")]);
}

#[test]
fn a_secret_the_user_saves_reaches_the_agent_as_a_file_only() {
    let harness = Harness::in_memory("secret", Vec::new());
    harness.send("t", "m1", "deploy it");
    let ask = |label: &'static str| {
        let state = Arc::downgrade(&harness.engine.state);
        thread::spawn(move || {
            let arguments = serde_json::json!({ "label": label, "reason": "To deploy." });
            secret_requests::request_secret(&state, "t", &arguments)
        })
    };
    let opened = |harness: &Harness| {
        harness.wait_for(|event| match event {
            Event::ItemAdded { item } => match item.content {
                ItemContent::SecretRequest {
                    status: RequestStatus::Pending,
                    ..
                } => Some(item.id),
                _ => None,
            },
            _ => None,
        })
    };

    let saving = ask("Deploy token");
    let request_id = opened(&harness);
    assert_eq!(harness.thread("t").status, ThreadStatus::WaitingForInput);
    harness
        .engine
        .answer_secret_request("t", &request_id, Some("s3cret"))
        .unwrap();
    let answer = saving.join().unwrap().unwrap();
    let declining = ask("Other token");
    let declined_id = opened(&harness);
    harness
        .engine
        .answer_secret_request("t", &declined_id, None)
        .unwrap();
    let declined = declining.join().unwrap().unwrap();

    assert_eq!(answer["status"], "saved");
    let file = answer["file"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "s3cret");
    assert_eq!(declined["status"], "declined");
    let items = harness.engine.transcript("t", None).unwrap().items;
    let recorded = serde_json::to_string(&items).unwrap();
    assert!(!recorded.contains("s3cret"));
    assert!(items.iter().any(|item| matches!(
        item.content,
        ItemContent::SecretRequest {
            saved: Some(true),
            status: RequestStatus::Resolved,
            ..
        }
    )));
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
}

/// A pull request with a comment that has two images, `41-74286b` and `41-c4a0ad`, and
/// another that repeats the first one, `42-74286b`.
fn pull_request_with_images() -> hoshi_forge::PullRequestConversation {
    let image =
        |name: &str| format!("![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/{name}.png)");
    let comment = |id: &str, body: String| hoshi_core::ReviewComment {
        id: id.into(),
        author: Some("Ana Lee".into()),
        body,
        created_at: "2026-11-09T12:00:00Z".into(),
        url: format!("https://bitbucket.org/acme/shop/pull-requests/12#comment-{id}"),
        source: String::new(),
        mentions: Vec::new(),
    };
    let cut_off = format!("Cut off,\nbefore {} and after {}", image("1"), image("2"));
    hoshi_forge::PullRequestConversation {
        number: 12,
        url: "https://bitbucket.org/acme/shop/pull-requests/12".into(),
        author: Some("ana".into()),
        body: String::new(),
        review_threads: vec![hoshi_core::ReviewThread {
            id: "41".into(),
            path: Some("src/login.css".into()),
            line: Some(18),
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![comment("41", cut_off), comment("42", image("1"))],
        }],
    }
}

fn ask_for_images(
    harness: &Harness,
    thread_id: &'static str,
    images: &'static [&'static str],
) -> thread::JoinHandle<Result<serde_json::Value, String>> {
    let state = Arc::downgrade(&harness.engine.state);
    let asked = lock(&harness.engine.state).agent_moment(thread_id);
    let conversation = pull_request_with_images();
    thread::spawn(move || {
        let arguments = serde_json::json!({ "images": images });
        image_requests::request_images(
            &state,
            thread_id,
            &asked,
            Vec::new(),
            &conversation,
            &arguments,
        )
    })
}

/// The next card for images to open: its id and the ids of its images.
fn opened_image_card(harness: &Harness) -> (String, Vec<hoshi_core::ImageComment>) {
    std::iter::from_fn(|| harness.events.recv_timeout(Duration::from_secs(10)).ok())
        .find_map(|event| match event {
            Event::ItemAdded { item } => match item.content {
                ItemContent::ImageRequest {
                    comments,
                    status: RequestStatus::Pending,
                    ..
                } => Some((item.id, comments)),
                _ => None,
            },
            _ => None,
        })
        .expect("a card for images")
}

fn pasted(id: &str, bytes: &[u8]) -> PastedImage {
    PastedImage {
        id: id.into(),
        mime_type: "image/png".into(),
        bytes: bytes.to_vec(),
    }
}

/// Waits until `calls` calls of `pull_request_images` wait for the user, and returns the
/// cards on screen.
fn image_cards_once_waiting(harness: &Harness, calls: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = lock(&harness.engine.state);
        let waiting: usize = state.image_waits.values().map(|card| card.calls()).sum();
        if waiting == calls {
            return state.model.pending_requests("t").len();
        }
        drop(state);
        assert!(Instant::now() < deadline, "the calls never waited");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn images_asked_for_again_while_their_card_is_open_share_it() {
    let harness = Harness::in_memory("comment-images-again", Vec::new());
    harness.send("t", "m1", "address the comments");
    let first = ask_for_images(&harness, "t", &["41-74286b", "41-c4a0ad"]);
    let (card, _) = opened_image_card(&harness);
    let again = ask_for_images(&harness, "t", &["41-c4a0ad", "42-74286b"]);
    assert_eq!(image_cards_once_waiting(&harness, 2), 1);

    let images = [
        pasted("41-74286b", b"before"),
        pasted("41-c4a0ad", b"after"),
    ];
    harness
        .engine
        .answer_image_request("t", &card, &images)
        .unwrap();

    for call in [first, again] {
        let answer = call.join().unwrap().unwrap();
        assert_eq!(answer["status"], "answered");
        assert_eq!(answer["images"].as_array().unwrap().len(), 2);
        assert_eq!(answer.get("notSeen"), None);
    }
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
}

#[test]
fn only_the_images_no_open_card_asks_for_get_a_new_one() {
    let harness = Harness::in_memory("comment-images-overlap", Vec::new());
    harness.send("t", "m1", "address the comments");
    let first = ask_for_images(&harness, "t", &["41-74286b"]);
    let (first_card, _) = opened_image_card(&harness);
    let both = ask_for_images(&harness, "t", &["41-74286b", "41-c4a0ad"]);
    let (second_card, comments) = opened_image_card(&harness);
    let slots: Vec<&str> = comments[0].images.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(slots, ["41-c4a0ad"]);

    let answer =
        |card: &str, images: &[PastedImage]| harness.engine.answer_image_request("t", card, images);
    assert_eq!(image_cards_once_waiting(&harness, 3), 2);
    answer(&second_card, &[pasted("41-c4a0ad", b"after")]).unwrap();
    assert_eq!(image_cards_once_waiting(&harness, 2), 1);
    answer(&first_card, &[pasted("41-74286b", b"before")]).unwrap();

    for (call, images) in [(first, 1), (both, 2)] {
        let answer = call.join().unwrap().unwrap();
        assert_eq!(answer["images"].as_array().unwrap().len(), images);
        assert_eq!(answer.get("notSeen"), None);
    }
}

#[test]
fn an_image_skipped_while_the_pull_request_was_read_is_not_asked_for_again() {
    let harness = Harness::in_memory("comment-images-skipped", Vec::new());
    harness.send("t", "m1", "address the comments");
    let first = ask_for_images(&harness, "t", &["41-74286b", "41-c4a0ad"]);
    let (card, _) = opened_image_card(&harness);
    let (asked, earlier) = {
        let mut state = lock(&harness.engine.state);
        let earlier = image_requests::cards_open_now(&mut state, "t");
        (state.agent_moment("t"), earlier)
    };
    harness
        .engine
        .answer_image_request("t", &card, &[pasted("41-74286b", b"before")])
        .unwrap();
    first.join().unwrap().unwrap();

    let state = Arc::downgrade(&harness.engine.state);
    let conversation = pull_request_with_images();
    let arguments = serde_json::json!({ "images": ["41-74286b", "41-c4a0ad"] });
    let again = thread::spawn(move || {
        image_requests::request_images(&state, "t", &asked, earlier, &conversation, &arguments)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !again.is_finished() {
        let cards = lock(&harness.engine.state)
            .model
            .pending_requests("t")
            .len();
        assert_eq!(cards, 0, "it asked for the image again");
        assert!(Instant::now() < deadline, "the call never ended");
        thread::sleep(Duration::from_millis(5));
    }
    let again = again.join().unwrap().unwrap();
    assert_eq!(again["status"], "answered");
    assert_eq!(again["images"][0]["id"], "41-74286b");
    assert_eq!(again["notSeen"], serde_json::json!(["41-c4a0ad"]));
}

#[test]
fn an_old_image_outlives_the_sweep_while_the_user_answers_for_another() {
    let harness = Harness::in_memory("comment-images-swept", Vec::new());
    harness.send("t", "m1", "address the comments");
    let known = ask_for_images(&harness, "t", &["41-74286b"]);
    let (card, _) = opened_image_card(&harness);
    harness
        .engine
        .answer_image_request("t", &card, &[pasted("41-74286b", b"before")])
        .unwrap();
    let known = known.join().unwrap().unwrap();
    let path = known["images"][0]["path"].as_str().unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| {
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(60 * 86_400))
        })
        .unwrap();

    let both = ask_for_images(&harness, "t", &["41-74286b", "41-c4a0ad"]);
    let (card, _) = opened_image_card(&harness);
    let folder = lock(&harness.engine.state).comment_images_dir.clone();
    crate::issues::sweep(&folder);
    harness
        .engine
        .answer_image_request("t", &card, &[pasted("41-c4a0ad", b"after")])
        .unwrap();

    let both = both.join().unwrap().unwrap();
    assert_eq!(both["images"].as_array().unwrap().len(), 2);
}

#[test]
fn an_image_the_user_pastes_reaches_the_agent_and_is_not_asked_for_again() {
    let harness = Harness::in_memory("comment-images", Vec::new());
    harness.send("t", "m1", "address the comments");
    let ask = |images| ask_for_images(&harness, "t", images);
    let opened = || opened_image_card(&harness);

    let asking = ask(&["41-74286b", "41-c4a0ad"]);
    let (request_id, comments) = opened();
    let folder = lock(&harness.engine.state).comment_images_dir.clone();
    let half_good = [pasted("41-74286b", b"before"), pasted("41-c4a0ad", b"")];
    assert!(
        harness
            .engine
            .answer_image_request("t", &request_id, &half_good)
            .is_err()
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(harness.thread("t").status, ThreadStatus::WaitingForInput);
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].text, "Cut off, before and after");
    assert_eq!(comments[0].line, Some(18));
    let answer = |request_id: &str, images: &[PastedImage]| {
        harness.engine.answer_image_request("t", request_id, images)
    };
    answer(
        &request_id,
        &[pasted("41-c4a0ad", b"after"), pasted("9-1", b"x")],
    )
    .unwrap();
    let first = asking.join().unwrap().unwrap();
    assert_eq!(first["status"], "answered");
    assert_eq!(first["notSeen"], serde_json::json!(["41-74286b"]));
    assert_eq!(first["images"].as_array().unwrap().len(), 1);
    assert_eq!(first["images"][0]["id"], "41-c4a0ad");
    let path = first["images"][0]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"after");
    assert!(answer(&request_id, &[]).is_err());

    let again = ask(&["41-74286b", "41-c4a0ad"]);
    let (request_id, comments) = opened();
    let slots: Vec<&str> = comments[0].images.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(slots, ["41-74286b"]);
    answer(&request_id, &[]).unwrap();
    assert_eq!(
        again.join().unwrap().unwrap()["notSeen"],
        serde_json::json!(["41-74286b"])
    );

    let known = ask(&["41-c4a0ad"]).join().unwrap().unwrap();
    assert_eq!(known["images"][0]["path"], path);
    harness
        .create_thread("other", ThreadWorkspace::Local)
        .unwrap();
    harness.send("other", "m2", "address the comments");
    let here = ask(&["41-74286b"]);
    let here_card = opened().0;
    let there = ask_for_images(&harness, "other", &["41-74286b"]);
    let there_card = opened().0;
    answer(&here_card, &[pasted("41-74286b", b"png")]).unwrap();
    let jpeg = PastedImage {
        mime_type: "image/jpeg".into(),
        ..pasted("41-74286b", b"jpeg")
    };
    harness
        .engine
        .answer_image_request("other", &there_card, &[jpeg])
        .unwrap();
    for call in [here, there] {
        call.join().unwrap().unwrap();
    }
    let latest = ask(&["41-74286b"]).join().unwrap().unwrap();
    let latest = latest["images"][0]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(latest).unwrap(), b"jpeg");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
    assert_eq!(known.get("notSeen"), None);
    assert!(ask(&["41-000000"]).join().unwrap().is_err());
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    let given: Vec<Option<u32>> = harness
        .engine
        .transcript("t", None)
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item.content {
            ItemContent::ImageRequest { given, .. } => Some(given),
            _ => None,
        })
        .collect();
    assert_eq!(given, [Some(1), Some(0), Some(1)]);
}

#[test]
fn an_agent_gets_the_images_it_read_of_even_when_the_comments_fail() {
    let (harness, forge) = bitbucket_harness("comment-images-tool");
    harness.send("t", "m1", "address the comments");
    let shot = |name: &str| format!("https://bitbucket.org/acme/shop/images/{name}.png");
    let id = |owner: &str, name: &str| {
        let (_, images) = comment_images::mark(owner, &format!("![]({})", shot(name)));
        images[0].id.clone()
    };
    let (described, commented) = (id("description", "1"), id("41", "2"));
    *forge.detail.lock().unwrap() = Some(PullRequestDetail {
        body: format!("Before ![]({})", shot("1")),
        review_threads: pull_request_with_images().review_threads,
        ..bitbucket_detail()
    });
    if let Some(detail) = forge.detail.lock().unwrap().as_mut() {
        detail.review_threads[0].comments[0].body = format!("After ![]({})", shot("2"));
    }
    let call = |tool: &'static str, arguments: serde_json::Value| {
        let state = Arc::downgrade(&harness.engine.state);
        thread::spawn(move || bitbucket_tools::call(&state, "t", tool, &arguments))
    };
    let ask = |images: &[&String]| {
        call(
            "pull_request_images",
            serde_json::json!({ "number": 12, "images": images }),
        )
    };
    let read = call("pull_request_read", serde_json::json!({ "number": 12 }));
    let read = read.join().unwrap().unwrap().to_string();
    for id in [&described, &commented] {
        assert!(read.contains(&format!("[image {id}]")), "{read}");
    }

    let both = ask(&[&described, &commented]);
    let (card, comments) = opened_image_card(&harness);
    let asked: Vec<&str> = comments
        .iter()
        .flat_map(|comment| &comment.images)
        .map(|image| image.id.as_str())
        .collect();
    assert_eq!(asked, [&described, &commented]);
    let answer = |card: &str, images: &[PastedImage]| {
        harness
            .engine
            .answer_image_request("t", card, images)
            .unwrap();
    };
    answer(&card, &[pasted(&commented, b"after")]);
    let both = both.join().unwrap().unwrap();
    assert_eq!(both["images"][0]["id"], serde_json::json!(commented));

    forge.comments_fail.store(true, Ordering::Relaxed);
    let unread = ask(&[&described, &commented]).join().unwrap().unwrap_err();
    assert!(unread.contains("timed out"), "{unread}");
    let alone = ask(&[&described]);
    let (card, _) = opened_image_card(&harness);
    answer(&card, &[pasted(&described, b"before")]);
    let alone = alone.join().unwrap().unwrap();
    assert_eq!(alone["images"][0]["id"], serde_json::json!(described));
}

#[test]
fn a_card_nobody_answers_is_withdrawn() {
    let harness = Harness::in_memory("card-timeout", Vec::new());
    harness.send("t", "m1", "address the comments");
    let content = ItemContent::ImageRequest {
        number: 12,
        comments: Vec::new(),
        status: RequestStatus::Pending,
        given: None,
    };
    let state = Arc::downgrade(&harness.engine.state);
    let asked = secret_requests::ask(&state, "t", content, Duration::ZERO, |state| {
        &mut state.image_waits
    });

    assert!(matches!(asked, Ok(secret_requests::Asked::TimedOut)));
    assert!(lock(&harness.engine.state).image_waits.is_empty());
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    let items = harness.engine.transcript("t", None).unwrap().items;
    assert!(items.iter().any(|item| matches!(
        item.content,
        ItemContent::ImageRequest {
            status: RequestStatus::Cancelled,
            ..
        }
    )));
}

/// A card for images opened in thread "t" for `wait`, and its id.
fn image_card(state: &mut State, wait: Duration) -> (String, secret_requests::Card<()>) {
    let content = ItemContent::ImageRequest {
        number: 12,
        comments: Vec::new(),
        status: RequestStatus::Pending,
        given: None,
    };
    let known: HashSet<String> = state.image_waits.keys().cloned().collect();
    let card =
        secret_requests::open(state, "t", content, wait, image_requests::image_waits).unwrap();
    let id = state.image_waits.keys().find(|id| !known.contains(*id));
    (id.unwrap().clone(), card)
}

fn wait_for_cards(
    harness: &Harness,
    cards: Vec<secret_requests::Card<()>>,
) -> thread::JoinHandle<Vec<secret_requests::Asked<()>>> {
    let state = Arc::downgrade(&harness.engine.state);
    thread::spawn(move || {
        secret_requests::wait_all(&cards, &state, "t", image_requests::image_waits).unwrap()
    })
}

#[test]
fn a_card_stays_open_for_the_last_call_that_joined_it() {
    use secret_requests::{Asked, DEFAULT_WAIT, join};
    let harness = Harness::in_memory("card-shared-timeout", Vec::new());
    harness.send("t", "m1", "address the comments");
    let waits = image_requests::image_waits;
    let cards = {
        let mut state = lock(&harness.engine.state);
        let (id, first) = image_card(&mut state, Duration::ZERO);
        let joined = join(&mut state.image_waits, &id, DEFAULT_WAIT).unwrap();
        let brief = join(&mut state.image_waits, &id, Duration::ZERO).unwrap();
        first.check(&mut state, "t", waits, Instant::now());
        assert!(state.model.pending_request(&id).is_some());
        first.check(&mut state, "t", waits, Instant::now() + DEFAULT_WAIT);
        assert!(state.model.pending_request(&id).is_none());
        assert!(state.image_waits.is_empty());
        [first, joined, brief]
    };

    for card in cards {
        let endings = wait_for_cards(&harness, vec![card]).join().unwrap();
        assert!(matches!(endings[..], [Asked::TimedOut]));
    }
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
}

#[test]
fn only_a_call_for_its_images_keeps_a_card_open_longer() {
    use secret_requests::{DEFAULT_WAIT, join};
    for (name, asks_again) in [("card-unrelated", false), ("card-related", true)] {
        let harness = Harness::in_memory(name, Vec::new());
        harness.send("t", "m1", "address the comments");
        ask_for_images(&harness, "t", &["41-74286b"]);
        let (id, _) = opened_image_card(&harness);
        assert_eq!(image_cards_once_waiting(&harness, 1), 1);
        let opened = Instant::now();
        thread::sleep(Duration::from_millis(20));

        image_requests::cards_open_now(&mut lock(&harness.engine.state), "t");
        if asks_again {
            ask_for_images(&harness, "t", &["41-74286b"]);
            assert_eq!(image_cards_once_waiting(&harness, 3), 1);
        }

        let mut state = lock(&harness.engine.state);
        let card = join(&mut state.image_waits, &id, Duration::ZERO).unwrap();
        let waits = image_requests::image_waits;
        card.check(&mut state, "t", waits, opened + DEFAULT_WAIT);
        assert_eq!(state.model.pending_request(&id).is_some(), asks_again);
    }
}

#[test]
fn a_card_times_out_while_its_call_waits_for_another() {
    use secret_requests::{Asked, DEFAULT_WAIT};
    let harness = Harness::in_memory("cards-own-timeout", Vec::new());
    harness.send("t", "m1", "address the comments");
    let (open_id, cards) = {
        let mut state = lock(&harness.engine.state);
        let (id, open) = image_card(&mut state, DEFAULT_WAIT);
        let (_, over) = image_card(&mut state, Duration::ZERO);
        (id, vec![open, over])
    };
    let call = wait_for_cards(&harness, cards);

    assert_eq!(image_cards_once_waiting(&harness, 1), 1);
    harness
        .engine
        .answer_image_request("t", &open_id, &[])
        .unwrap();

    let endings = call.join().unwrap();
    assert!(matches!(
        endings[..],
        [Asked::Answered(()), Asked::TimedOut]
    ));
}

#[test]
fn a_stopped_turn_ends_every_call_waiting_for_images_and_the_late_ones() {
    let harness = Harness::in_memory("cards-stopped", Vec::new());
    harness.send("t", "m1", "address the comments");
    let asked = lock(&harness.engine.state).agent_moment("t");
    let first = ask_for_images(&harness, "t", &["41-74286b"]);
    opened_image_card(&harness);
    let both = ask_for_images(&harness, "t", &["41-74286b", "41-c4a0ad"]);
    assert_eq!(image_cards_once_waiting(&harness, 3), 2);

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    for call in [first, both] {
        assert_eq!(call.join().unwrap().unwrap()["status"], "cancelled");
    }
    assert!(lock(&harness.engine.state).image_waits.is_empty());

    harness.send("t", "m2", "go on");
    assert!(late_call(&harness, &asked).unwrap_err().contains("over"));
    assert!(lock(&harness.engine.state).image_waits.is_empty());
}

/// Asks for an image in thread "t" for an agent that `asked` earlier.
fn late_call(
    harness: &Harness,
    asked: &agent_repository::Moment,
) -> Result<serde_json::Value, String> {
    let (state, asked) = (Arc::downgrade(&harness.engine.state), asked.clone());
    let (ended, answer) = mpsc::channel();
    thread::spawn(move || {
        let conversation = pull_request_with_images();
        let arguments = serde_json::json!({ "images": ["41-74286b"] });
        let _ = ended.send(image_requests::request_images(
            &state,
            "t",
            &asked,
            Vec::new(),
            &conversation,
            &arguments,
        ));
    });
    answer
        .recv_timeout(Duration::from_secs(10))
        .expect("a late call must not wait for the user")
}

#[test]
fn no_card_for_images_opens_while_the_turn_is_being_stopped() {
    let harness = Harness::in_memory("cards-stopping", Vec::new());
    harness.send("t", "m1", "address the comments");
    let asked = {
        let mut state = lock(&harness.engine.state);
        let asked = state.agent_moment("t");
        assert!(state.hold_for_stop("t"));
        assert_eq!(state.agent_moment("t"), asked);
        asked
    };

    assert!(late_call(&harness, &asked).unwrap_err().contains("over"));
    assert!(lock(&harness.engine.state).image_waits.is_empty());
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
}

#[test]
fn a_card_for_images_left_open_closes_with_the_app() {
    let dir = scratch_dir("card-restart");
    let database = dir.join("state.sqlite");
    let store = Store::open(&database).unwrap();
    let harness = Harness::new("card-restart", dir, store, Vec::new());
    harness.send("t", "m1", "address the comments");
    let turn_id = harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } => Some(turn_id),
        _ => None,
    });
    let item = hoshi_core::ThreadItem {
        id: "card".into(),
        thread_id: "t".into(),
        created_at: now(),
        content: ItemContent::ImageRequest {
            number: 12,
            comments: Vec::new(),
            status: RequestStatus::Pending,
            given: None,
        },
    };
    lock(&harness.engine.state)
        .commit(&[Event::ItemAdded { item }], &now())
        .unwrap();
    assert_eq!(harness.thread("t").active_turn_id, Some(turn_id));
    drop(harness);

    let (engine, ..) = reopen("card-restart", &database);

    let card = engine.thread_item("t", "card").unwrap().unwrap();
    assert!(matches!(
        card.content,
        ItemContent::ImageRequest {
            status: RequestStatus::Cancelled,
            ..
        }
    ));
    assert!(engine.answer_image_request("t", "card", &[]).is_err());
}

#[test]
fn a_git_action_commits_on_a_new_branch_and_pushes_it() {
    let origin = git::tests::temp_repository("engine-git-origin");
    let origin_dir = origin.to_string_lossy().into_owned();
    git::stdout(
        &origin_dir,
        &["config", "receive.denyCurrentBranch", "ignore"],
    )
    .unwrap();
    let repo = git::tests::temp_repository("engine-git-action");
    let harness = Harness::new(
        "git-action",
        repo.clone(),
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    git::stdout(&harness.root, &["remote", "add", "origin", &origin_dir]).unwrap();
    git::stdout(&harness.root, &["fetch", "origin"]).unwrap();
    std::fs::write(repo.join("login.txt"), "fixed\n").unwrap();
    let request = |message: Option<&str>| GitActionRequest {
        action: GitAction::CommitPush,
        message: message.map(Into::into),
        paths: None,
        new_branch: true,
        draft: false,
    };

    assert_eq!(
        harness
            .engine
            .run_git_action("t", &request(None))
            .unwrap_err(),
        CommandError::CommitMessageUnavailable {
            thread_id: "t".into()
        }
    );
    let before = harness.engine.git_status("t").unwrap();
    assert!(before.has_changes && before.has_remote);
    let message = "fix: stop the login loop\n\n- keep it";
    let result = harness
        .engine
        .run_git_action("t", &request(Some(message)))
        .unwrap();

    assert_eq!(result.subject.as_deref(), Some("fix: stop the login loop"));
    let branch = "hoshi/fix-stop-the-login-loop";
    assert_eq!(result.pushed.as_deref(), Some(branch));
    let after = harness.engine.git_status("t").unwrap();
    assert!(!after.has_changes && after.has_upstream);
    assert_eq!(after.branch.as_deref(), Some(branch));
    assert!(git::branch_tip(&origin_dir, branch).is_some());
    let _ = std::fs::remove_dir_all(&origin);
}

/// Bitbucket as far as opening pull requests goes.
#[derive(Default)]
struct FakeBitbucket {
    /// Merges wait in a queue instead of landing.
    queues: std::sync::atomic::AtomicBool,
    /// The next read after a merge still shows the pull request open.
    lags: std::sync::atomic::AtomicBool,
    /// Pull requests turn out closed, and without a head, once something was done to them.
    closed_after: std::sync::atomic::AtomicBool,
    /// Pull requests can't be read once something was done to them.
    unreadable_after: std::sync::atomic::AtomicBool,
    opened: Mutex<Vec<hoshi_forge::NewPullRequest>>,
    opened_in: Mutex<Vec<RepositoryRef>>,
    /// The comments of pull requests can't be read alone.
    comments_fail: std::sync::atomic::AtomicBool,
    /// The detail of every opened pull request, when they have one.
    detail: Mutex<Option<PullRequestDetail>>,
    acted: Mutex<Vec<PullRequestAction>>,
    /// The head someone pushes as soon as the next change is made.
    pushed: Mutex<Option<String>>,
    head: Mutex<Option<String>>,
    /// Runs once, when the thread that set it next looks up a branch's pull request or reads
    /// the detail of one.
    on_lookup: Mutex<Option<OnLookup>>,
}

type OnLookup = (thread::ThreadId, Box<dyn FnOnce() + Send>);

impl FakeBitbucket {
    fn on_next_lookup(&self, run: impl FnOnce() + Send + 'static) {
        *self.on_lookup.lock().unwrap() = Some((thread::current().id(), Box::new(run)));
    }

    fn looked_up(&self) {
        let run = self
            .on_lookup
            .lock()
            .unwrap()
            .take_if(|(thread, _)| *thread == thread::current().id());
        if let Some((_, run)) = run {
            run();
        }
    }

    fn pull_request(opened: &hoshi_forge::NewPullRequest) -> PullRequest {
        PullRequest {
            forge: ForgeKind::Bitbucket,
            number: 12,
            title: opened.title.clone(),
            url: "https://bitbucket.org/acme/shop/pull-requests/12".into(),
            author: Some("ana".into()),
            head_branch: opened.head.clone(),
            head_sha: Some("1234567890ab".into()),
            base_branch: opened.base.clone(),
            state: hoshi_core::PullRequestState::Open,
            checks: None,
            unresolved_comments: 0,
            open_tasks: 0,
            changes_requested: false,
            turn: None,
            conflicts: false,
            additions: 0,
            deletions: 0,
            updated_at: "2026-11-09T12:00:00Z".into(),
        }
    }
}

impl FakeBitbucket {
    fn merged(&self) -> bool {
        !self.queues.load(Ordering::Relaxed)
            && self
                .acted
                .lock()
                .unwrap()
                .iter()
                .any(|action| matches!(action, PullRequestAction::Merge { .. }))
    }
}

fn people(all: &[(&str, &str, &str)]) -> Vec<hoshi_core::ReviewerCandidate> {
    all.iter()
        .map(|(id, login, name)| hoshi_core::ReviewerCandidate {
            id: (*id).into(),
            login: (*login).into(),
            name: Some((*name).into()),
            shares_login: all.iter().filter(|(_, other, _)| other == login).count() > 1,
        })
        .collect()
}

impl Forge for FakeBitbucket {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Bitbucket
    }
    fn viewer(&self) -> Result<String, ForgeError> {
        Ok("ana".into())
    }
    fn pull_request_for_branch(
        &self,
        _: &RepositoryRef,
        branch: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        self.looked_up();
        Ok(self
            .opened
            .lock()
            .unwrap()
            .iter()
            .find(|opened| opened.head == branch)
            .map(Self::pull_request))
    }
    fn pull_request(&self, _: &RepositoryRef, number: u32) -> Result<PullRequest, ForgeError> {
        let acted = !self.acted.lock().unwrap().is_empty();
        if self.unreadable_after.load(Ordering::Relaxed) && acted {
            return Err(ForgeError::Network("timed out".into()));
        }
        let closed = self.closed_after.load(Ordering::Relaxed) && acted;
        let lags = self.merged() && self.lags.swap(false, Ordering::Relaxed);
        self.opened
            .lock()
            .unwrap()
            .iter()
            .map(Self::pull_request)
            .find(|pull_request| pull_request.number == number)
            .map(|pull_request| PullRequest {
                head_sha: (self.head.lock().unwrap().clone())
                    .or(pull_request.head_sha)
                    .filter(|_| !closed),
                state: if closed {
                    hoshi_core::PullRequestState::Closed
                } else if self.merged() && !lags {
                    hoshi_core::PullRequestState::Merged
                } else {
                    pull_request.state
                },
                ..pull_request
            })
            .ok_or(ForgeError::NotFound)
    }
    fn search_pull_requests(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        Ok(Vec::new())
    }
    fn pull_request_detail(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<PullRequestDetail, ForgeError> {
        self.looked_up();
        let detail = self.detail.lock().unwrap().clone();
        detail.ok_or(ForgeError::NotFound)
    }
    fn pull_request_conversation(
        &self,
        repository: &RepositoryRef,
        number: u32,
        comments: bool,
    ) -> Result<hoshi_forge::PullRequestConversation, ForgeError> {
        if comments && self.comments_fail.load(Ordering::Relaxed) {
            return Err(ForgeError::Network("timed out".into()));
        }
        let summary = self.pull_request(repository, number)?;
        let detail = self.pull_request_detail(repository, number)?;
        Ok(hoshi_forge::PullRequestConversation {
            number: summary.number,
            url: summary.url,
            author: summary.author,
            body: detail.body,
            review_threads: if comments {
                detail.review_threads
            } else {
                Vec::new()
            },
        })
    }
    fn pull_request_files(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<Vec<hoshi_forge::PullRequestFile>, ForgeError> {
        Ok(Vec::new())
    }
    fn act(
        &self,
        _: &RepositoryRef,
        _: u32,
        _: &str,
        action: &PullRequestAction,
    ) -> Result<(), ForgeError> {
        if matches!(action, PullRequestAction::RequestReviewers { ids } if ids.contains(&"{2}".into()))
        {
            return Err(ForgeError::AuthorAsReviewer);
        }
        self.acted.lock().unwrap().push(action.clone());
        if let Some(head) = self.pushed.lock().unwrap().take() {
            *self.head.lock().unwrap() = Some(head);
        }
        Ok(())
    }
    fn create_pull_request(
        &self,
        repository: &RepositoryRef,
        pull_request: &hoshi_forge::NewPullRequest,
    ) -> Result<PullRequest, ForgeError> {
        self.opened.lock().unwrap().push(pull_request.clone());
        self.opened_in.lock().unwrap().push(repository.clone());
        Ok(Self::pull_request(pull_request))
    }
    fn reviewer_candidates(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<hoshi_core::ReviewerCandidate>, ForgeError> {
        Ok(people(&[
            ("{2}", "ana", "Ana Lee"),
            ("{3}", "dee", "Dee Park"),
            ("{4}", "bo", "Bo Chen"),
            ("{5}", "bo", "Bo Ruiz"),
            ("{7}", "cleo", "Cleo Park"),
        ]))
    }
    fn reviewers(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<Vec<hoshi_core::ReviewerCandidate>, ForgeError> {
        Ok(people(&[
            ("{3}", "dee", "Dee Park"),
            ("{5}", "bo", "Bo Ruiz"),
            ("{6}", "gus", "Gus Old"),
        ]))
    }
    fn labels(&self, _: &RepositoryRef) -> Result<Vec<PullRequestLabel>, ForgeError> {
        Ok(Vec::new())
    }
    fn repository(&self, _: &RepositoryRef) -> Result<RemoteRepository, ForgeError> {
        Err(ForgeError::NotFound)
    }
}

#[test]
fn a_turn_reads_its_project_origin_when_the_read_at_start_has_not_come_to_it() {
    let repo = git::tests::temp_repository("engine-origin-late");
    let harness = Harness::new(
        "origin-late",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness
        .engine
        .set_forges(vec![Arc::new(FakeBitbucket::default())]);
    harness.send("t", "m1", "hi");
    harness.wait_for_turn_end();
    git_in(
        &harness.root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let mut state = lock(&harness.engine.state);
    state.repositories.remove("p");
    state.origins_read.remove("p");
    assert!(!state.opens_pull_requests("t"));

    state.read_origin("t");

    assert!(state.opens_pull_requests("t"));
}

#[test]
fn a_project_notices_origin_added_changed_and_removed_after_start() {
    let repo = git::tests::temp_repository("engine-origin-changes");
    let config_path = repo.join(".git").join("config");
    let harness = Harness::new(
        "origin-changes",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .engine
        .set_forges(vec![Arc::new(FakeBitbucket::default())]);
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    lock(&harness.engine.state).watcher = None;
    assert!(!lock(&harness.engine.state).repositories.contains_key("p"));

    git_in(
        &harness.root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    {
        let mut state = lock(&harness.engine.state);
        state.read_origin("t");
        assert!(state.opens_pull_requests("t"));
        assert_eq!(
            state.repositories.get("p").map(|repo| (
                repo.forge,
                repo.owner.as_str(),
                repo.name.as_str()
            )),
            Some((ForgeKind::Bitbucket, "acme", "shop"))
        );
    }

    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/other.git",
        ],
    );
    {
        let mut state = lock(&harness.engine.state);
        state.read_origin("t");
        assert!(!state.opens_pull_requests("t"));
        assert_eq!(
            state.repositories.get("p").map(|repo| (
                repo.forge,
                repo.owner.as_str(),
                repo.name.as_str()
            )),
            Some((ForgeKind::Github, "acme", "other"))
        );
    }

    let original_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "[broken\n").unwrap();
    {
        let mut state = lock(&harness.engine.state);
        state.read_origin("t");
        assert_eq!(
            state.repositories.get("p").map(|repo| repo.name.as_str()),
            Some("other")
        );
    }
    std::fs::write(&config_path, &original_config).unwrap();

    git_in(&harness.root, &["remote", "remove", "origin"]);
    {
        let mut state = lock(&harness.engine.state);
        state.read_origin("t");
        assert!(!state.repositories.contains_key("p"));
    }
}

#[test]
fn git_watcher_refreshes_project_repository_when_origin_changes() {
    let repo = git::tests::temp_repository("engine-origin-watch");
    let harness = Harness::new(
        "origin-watch",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .engine
        .set_forges(vec![Arc::new(FakeBitbucket::default())]);
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));

    git_in(
        &harness.root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| {
                repo.forge == ForgeKind::Bitbucket && repo.owner == "acme" && repo.name == "shop"
            })
    });

    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/renamed.git",
        ],
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "renamed")
    });

    git_in(&harness.root, &["remote", "remove", "origin"]);
    wait_until(|| !lock(&harness.engine.state).repositories.contains_key("p"));
}

#[test]
fn stale_origin_snapshot_is_rejected_even_on_first_read() {
    let repo = git::tests::temp_repository("engine-origin-stale-first");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/first.git",
        ],
    );
    let harness = Harness::new(
        "origin-stale-first",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    lock(&harness.engine.state).watcher = None;

    let stale = state::read_origin_snapshot(&harness.root).unwrap();
    {
        let mut state = lock(&harness.engine.state);
        state.origins_read.remove("p");
        state.repositories.remove("p");
    }
    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/second.git",
        ],
    );

    {
        let mut state = lock(&harness.engine.state);
        let generation = state.next_origin_generation();
        assert_eq!(
            state.record_origin_read("p", generation, stale),
            state::OriginRecord::Stale
        );
        assert!(!state.origins_read.contains_key("p"));
        assert!(!state.repositories.contains_key("p"));
    }

    refresh_project_origin(&harness.engine.state, "p", false);
    assert_eq!(
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .map(|repo| repo.name.as_str()),
        Some("second")
    );
}

#[test]
fn repository_subdirectory_recovers_after_corrupt_config_is_repaired() {
    let repo = git::tests::temp_repository("engine-origin-subdir-corrupt");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let subdir = repo.join("packages").join("app");
    std::fs::create_dir_all(&subdir).unwrap();
    let config_path = repo.join(".git").join("config");
    let original_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "[broken\n").unwrap();

    let harness = Harness::new(
        "origin-subdir-corrupt",
        subdir,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .origin_failures
            .contains_key("p")
    });
    assert!(!lock(&harness.engine.state).origins_read.contains_key("p"));
    assert!(!lock(&harness.engine.state).repositories.contains_key("p"));

    std::fs::write(&config_path, &original_config).unwrap();
    refresh_project_origin(&harness.engine.state, "p", false);
    assert_eq!(
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .map(|repo| (repo.forge, repo.owner.as_str(), repo.name.as_str())),
        Some((ForgeKind::Bitbucket, "acme", "shop"))
    );
}

#[test]
fn non_git_project_initialized_later_is_watched_and_tracks_origin() {
    let dir = scratch_dir("origin-non-git-init");
    let harness = Harness::new(
        "origin-non-git-init",
        dir,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    assert!(!lock(&harness.engine.state).repositories.contains_key("p"));

    git_in(&harness.root, &["init", "--initial-branch=main"]);
    git_in(
        &harness.root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    refresh_project_origin(&harness.engine.state, "p", false);
    assert_eq!(
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .map(|repo| repo.name.as_str()),
        Some("shop")
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .watcher
            .as_ref()
            .is_some_and(|watcher| watcher.is_watching("p"))
    });

    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/renamed.git",
        ],
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "renamed")
    });
}

#[test]
fn equal_length_origin_change_with_same_mtime_refreshes_on_config_notification() {
    let repo = git::tests::temp_repository("engine-origin-same-stamp");
    let config_path = repo.join(".git").join("config");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/aaaa.git",
        ],
    );
    let harness = Harness::new(
        "origin-same-stamp",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "aaaa")
    });
    lock(&harness.engine.state).watcher = None;

    let modified = std::fs::metadata(&config_path).unwrap().modified().unwrap();
    let config = std::fs::read_to_string(&config_path).unwrap();
    let updated = config.replace("aaaa.git", "bbbb.git");
    assert_eq!(config.len(), updated.len());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&config_path)
        .unwrap();
    std::io::Write::write_all(&mut &file, updated.as_bytes()).unwrap();
    file.set_modified(modified).unwrap();
    drop(file);

    refresh_projects(
        &Arc::downgrade(&harness.engine.state),
        &[ProjectGitChange {
            project_id: "p".into(),
            config_changed: true,
        }],
    );
    assert_eq!(
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .map(|repo| repo.name.as_str()),
        Some("bbbb")
    );
}

#[test]
fn startup_without_origin_clears_persisted_unlinked_pr_and_watch_while_keeping_link() {
    startup_clears_an_unlinked_pull_request("startup-no-origin", |_| {});
}

#[test]
fn startup_in_a_folder_no_longer_a_repository_clears_its_unlinked_pull_request() {
    startup_clears_an_unlinked_pull_request("startup-plain-folder", |root| {
        std::fs::remove_dir_all(Path::new(root).join(".git")).unwrap();
    });
}

fn startup_clears_an_unlinked_pull_request(name: &str, while_closed: impl FnOnce(&str)) {
    let repo = git::tests::temp_repository(&format!("engine-{name}"));
    let root = dunce::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let data_dir = scratch_dir(&format!("{name}-data"));
    let database = data_dir.join("state.sqlite");

    let store = Store::open(&database).unwrap();
    let unlinked_pr = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/unlinked".into(),
        base: "main".into(),
        title: "Unlinked".into(),
        body: String::new(),
        draft: false,
    });
    let linked_pr = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/linked".into(),
        base: "main".into(),
        title: "Linked".into(),
        body: String::new(),
        draft: false,
    });
    let engine = Engine::from_store(store, &data_dir, Arc::new(|_| {})).unwrap();
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Repo".into(),
            workspace_root: root.clone(),
        })
        .unwrap();
    for id in ["t1", "t2"] {
        engine
            .dispatch(Command::ThreadCreate {
                thread_id: id.into(),
                project_id: Some("p".into()),
                title: id.into(),
                provider: hoshi_core::DEFAULT_PROVIDER.into(),
                model: None,
                effort: None,
                fast_mode: false,
                ultracode: false,
                access_mode: hoshi_core::AccessMode::FullAccess,
                plan_mode: false,
                workspace: ThreadWorkspace::Local,
            })
            .unwrap();
    }
    wait_until(|| lock(&engine.state).origins_read.contains_key("p"));
    {
        let mut state = lock(&engine.state);
        state
            .store
            .save_pull_request(&ThreadPullRequest {
                thread_id: "t1".into(),
                pull_request: Some(unlinked_pr),
            })
            .unwrap();
        state.store.link_pull_request("t2", &linked_pr).unwrap();
        state
            .store
            .save_pull_request_watch("t1", &hoshi_core::PullRequestWatch::default())
            .unwrap();
        state
            .store
            .save_pull_request_watch("t2", &hoshi_core::PullRequestWatch::default())
            .unwrap();
    }
    drop(engine);
    while_closed(&root);

    let cleared_details = Arc::new(Mutex::new(Vec::<String>::new()));
    let cleared_prs = Arc::new(Mutex::new(Vec::<String>::new()));
    let notify: Notify = {
        let cleared_details = cleared_details.clone();
        let cleared_prs = cleared_prs.clone();
        Arc::new(move |notification| match notification {
            Notification::PullRequestDetailCleared(thread_id) => {
                cleared_details.lock().unwrap().push(thread_id);
            }
            Notification::PullRequest(update) if update.pull_request.is_none() => {
                cleared_prs.lock().unwrap().push(update.thread_id);
            }
            _ => {}
        })
    };
    let restarted = Engine::from_store(Store::open(&database).unwrap(), &data_dir, notify).unwrap();
    wait_until(|| lock(&restarted.state).origins_read.contains_key("p"));

    {
        let state = lock(&restarted.state);
        assert!(state.pull_requests.get("t1").is_none());
        let known = state.agent_repositories["t1"].repository.as_deref();
        assert!(known.unwrap().ends_with("/shop"));
        assert_eq!(state.pull_request_links.get("t2"), Some(&12));
        assert_eq!(state.watches.keys().collect::<Vec<_>>(), ["t2"]);
        let saved = state.store.pull_request_watches().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].0, "t2");
    }
    assert!(cleared_prs.lock().unwrap().contains(&"t1".to_owned()));
    assert!(cleared_details.lock().unwrap().contains(&"t2".to_owned()));
}

#[test]
fn removing_project_while_origin_read_is_in_flight_leaves_no_stale_state() {
    let repo = git::tests::temp_repository("engine-origin-remove-race");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let harness = Harness::new(
        "origin-remove-race",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    let snapshot = state::read_origin_snapshot(&harness.root).unwrap();

    harness
        .engine
        .dispatch(Command::ProjectRemove {
            project_id: "p".into(),
        })
        .unwrap();
    let mut state = lock(&harness.engine.state);
    let generation = state.next_origin_generation();
    assert_eq!(
        state.record_origin_read("p", generation, snapshot),
        state::OriginRecord::Ignored
    );
    assert!(!state.origins_read.contains_key("p"));
    assert!(!state.repositories.contains_key("p"));
}

#[test]
fn native_git_action_refreshes_changed_origin_before_creating_pull_request() {
    let new_remote = scratch_dir("engine-git-action-new-remote");
    let new_remote_dir = new_remote.to_string_lossy().into_owned();
    git_in(&new_remote_dir, &["init", "--bare"]);
    let repo = git::tests::temp_repository("engine-git-action-origin-change");
    let repo_dir = repo.to_string_lossy().into_owned();
    git_in(
        &repo_dir,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/old.git",
        ],
    );
    git_in(&repo_dir, &["switch", "-c", "fix/login"]);
    git_in(&repo_dir, &["commit", "--allow-empty", "-m", "fix: login"]);
    let tip = git_in(&repo_dir, &["rev-parse", "HEAD"]);
    // Simulate a stale remote-tracking ref from the old repository so status reports ahead == 0.
    git_in(
        &repo_dir,
        &["update-ref", "refs/remotes/origin/fix/login", &tip],
    );
    git_in(&repo_dir, &["config", "branch.fix/login.remote", "origin"]);
    git_in(
        &repo_dir,
        &["config", "branch.fix/login.merge", "refs/heads/fix/login"],
    );

    let harness = Harness::new(
        "git-action-origin-change",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "old")
    });
    lock(&harness.engine.state).watcher = None;

    let push_target = new_remote_dir.replace('\\', "/");
    git_in(
        &harness.root,
        &[
            "config",
            "core.sshCommand",
            &format!("sh -c 'exec git-receive-pack \"{push_target}\"' _"),
        ],
    );
    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://git@bitbucket.org/acme/new.git",
        ],
    );
    harness
        .engine
        .run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        )
        .unwrap();

    let opened_in = forge.opened_in.lock().unwrap();
    assert_eq!(opened_in.len(), 1);
    assert_eq!(opened_in[0].name, "new");
    assert_eq!(
        git::branch_tip(&new_remote_dir, "fix/login").as_deref(),
        Some(tip.as_str())
    );
}

#[test]
fn pull_request_publishing_rejects_mismatched_origin_pushurl() {
    let repo = git::tests::temp_repository("engine-mismatched-pushurl");
    let repo_dir = repo.to_string_lossy().into_owned();
    git_in(
        &repo_dir,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/a.git",
        ],
    );
    git_in(
        &repo_dir,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "https://bitbucket.org/acme/b.git",
        ],
    );
    git_in(&repo_dir, &["switch", "-c", "fix/login"]);
    git_in(&repo_dir, &["commit", "--allow-empty", "-m", "fix: login"]);

    let harness = Harness::new(
        "mismatched-pushurl",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "a")
    });

    assert!(matches!(
        harness.engine.run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        ),
        Err(CommandError::ForgeUnavailable)
    ));

    let state = Arc::downgrade(&harness.engine.state);
    let err = pull_request_tool::create_pull_request(
        &state,
        "t",
        &serde_json::json!({ "title": "Fix", "description": "Done" }),
    )
    .unwrap_err();
    assert!(err.contains("push destination"), "{err}");
    assert!(forge.opened_in.lock().unwrap().is_empty());

    let local_push = scratch_dir("engine-mismatched-local-pushurl");
    let local_push_dir = local_push.to_string_lossy().into_owned();
    git_in(&local_push_dir, &["init", "--bare"]);
    git_in(
        &harness.root,
        &["remote", "set-url", "--push", "origin", &local_push_dir],
    );
    assert!(matches!(
        harness.engine.run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        ),
        Err(CommandError::ForgeUnavailable)
    ));
    let err = pull_request_tool::create_pull_request(
        &state,
        "t",
        &serde_json::json!({ "title": "Fix", "description": "Done" }),
    )
    .unwrap_err();
    assert!(err.contains("push destination"), "{err}");
    assert!(git::branch_tip(&local_push_dir, "fix/login").is_none());
    assert!(forge.opened_in.lock().unwrap().is_empty());

    // Restore a valid shared push URL, then override both fetch and push URLs to a local
    // repository in a thread worktree via extensions.worktreeConfig + url.*.insteadOf.
    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "https://bitbucket.org/acme/a.git",
        ],
    );
    git_in(
        &harness.root,
        &["config", "extensions.worktreeConfig", "true"],
    );
    harness
        .create_thread("wt123456", ThreadWorkspace::NewWorktree)
        .unwrap();
    let wt_dir = harness.thread("wt123456").worktree_path.clone().unwrap();
    let wt_branch = git::current_branch(&wt_dir).unwrap();
    git_in(&wt_dir, &["commit", "--allow-empty", "-m", "fix: wt"]);
    let local_instead_of = local_push_dir.replace('\\', "/");
    git_in(
        &wt_dir,
        &[
            "config",
            "--worktree",
            &format!("url.{local_instead_of}.insteadOf"),
            "https://bitbucket.org/acme/a.git",
        ],
    );
    assert_eq!(
        git::read_origin_url(&wt_dir).unwrap().as_deref(),
        Some(local_instead_of.as_str())
    );
    assert_eq!(
        git::read_origin_push_urls(&wt_dir).unwrap(),
        vec![local_instead_of.clone()]
    );
    assert!(matches!(
        harness.engine.run_git_action(
            "wt123456",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        ),
        Err(CommandError::ForgeUnavailable)
    ));
    let err = pull_request_tool::create_pull_request(
        &state,
        "wt123456",
        &serde_json::json!({ "title": "Fix", "description": "Done" }),
    )
    .unwrap_err();
    assert!(err.contains("push destination"), "{err}");
    assert!(git::branch_tip(&local_push_dir, &wt_branch).is_none());
    assert!(forge.opened_in.lock().unwrap().is_empty());
}

#[test]
fn pull_request_publishing_ignores_pushinsteadof_when_origin_has_explicit_pushurl() {
    let real_remote = scratch_dir("engine-pushinsteadof-real");
    let real_remote_dir = real_remote.to_string_lossy().into_owned();
    git_in(&real_remote_dir, &["init", "--bare"]);
    let wrong_remote = scratch_dir("engine-pushinsteadof-wrong");
    let wrong_remote_dir = wrong_remote.to_string_lossy().into_owned();
    git_in(&wrong_remote_dir, &["init", "--bare"]);

    let repo = git::tests::temp_repository("engine-pushinsteadof-explicit-pushurl");
    let repo_dir = repo.to_string_lossy().into_owned();
    let real_target = real_remote_dir.replace('\\', "/");
    let wrong_target = wrong_remote_dir.replace('\\', "/");
    git_in(
        &repo_dir,
        &[
            "remote",
            "add",
            "origin",
            "ssh://git@bitbucket.org/acme/a.git",
        ],
    );
    git_in(
        &repo_dir,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "ssh://git@bitbucket.org/acme/a.git",
        ],
    );
    git_in(
        &repo_dir,
        &[
            "config",
            &format!("url.{wrong_target}.pushInsteadOf"),
            "ssh://git@bitbucket.org/acme/a.git",
        ],
    );
    git_in(
        &repo_dir,
        &[
            "config",
            "core.sshCommand",
            &format!("sh -c 'exec git-receive-pack \"{real_target}\"' _"),
        ],
    );
    git_in(&repo_dir, &["switch", "-c", "fix/action"]);
    git_in(&repo_dir, &["commit", "--allow-empty", "-m", "fix: action"]);
    let action_tip = git_in(&repo_dir, &["rev-parse", "HEAD"]);

    let harness = Harness::new(
        "pushinsteadof-explicit-pushurl",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "a")
    });

    harness
        .engine
        .run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        )
        .unwrap();
    assert_eq!(
        git::branch_tip(&real_remote_dir, "fix/action").as_deref(),
        Some(action_tip.as_str())
    );
    assert!(git::branch_tip(&wrong_remote_dir, "fix/action").is_none());

    git_in(&harness.root, &["switch", "-c", "fix/tool"]);
    git_in(
        &harness.root,
        &["commit", "--allow-empty", "-m", "fix: tool"],
    );
    let tool_tip = git_in(&harness.root, &["rev-parse", "HEAD"]);
    let state = Arc::downgrade(&harness.engine.state);
    pull_request_tool::create_pull_request(
        &state,
        "t",
        &serde_json::json!({ "title": "Fix tool", "description": "Done" }),
    )
    .unwrap();
    assert_eq!(
        git::branch_tip(&real_remote_dir, "fix/tool").as_deref(),
        Some(tool_tip.as_str())
    );
    assert!(git::branch_tip(&wrong_remote_dir, "fix/tool").is_none());
    assert_eq!(forge.opened_in.lock().unwrap().len(), 2);
}

#[test]
fn pull_request_publishing_ignores_url_rewrites_added_after_the_destination_is_verified() {
    const VERIFIED: &str = "ssh://git@bitbucket.org/acme/a.git";
    let real_remote = scratch_dir("engine-late-rewrite-real");
    let real_remote_dir = real_remote.to_string_lossy().into_owned();
    git_in(&real_remote_dir, &["init", "--bare"]);
    let wrong_remote = scratch_dir("engine-late-rewrite-wrong");
    let wrong_remote_dir = wrong_remote.to_string_lossy().into_owned();
    git_in(&wrong_remote_dir, &["init", "--bare"]);
    let real_target = real_remote_dir.replace('\\', "/");
    let wrong_rules = format!("url.{}", wrong_remote_dir.replace('\\', "/"));

    let repo = git::tests::temp_repository("engine-late-rewrite");
    let repo_dir = repo.to_string_lossy().into_owned();
    git_in(&repo_dir, &["remote", "add", "origin", "acme:a.git"]);
    for (key, value) in [
        ("url.ssh://git@bitbucket.org/acme/.insteadOf", "acme:"),
        (
            "core.sshCommand",
            &format!("sh -c 'exec git-receive-pack \"{real_target}\"' _"),
        ),
    ] {
        git_in(&repo_dir, &["config", key, value]);
    }
    git_in(&repo_dir, &["switch", "-c", "fix/action"]);
    git_in(&repo_dir, &["commit", "--allow-empty", "-m", "fix: action"]);
    let action_tip = git_in(&repo_dir, &["rev-parse", "HEAD"]);

    let harness = Harness::new(
        "late-rewrite",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "a")
    });
    let redirect = {
        let root = harness.root.clone();
        let wrong_rules = wrong_rules.clone();
        move || {
            for rule in ["insteadOf", "pushInsteadOf"] {
                for prefix in [VERIFIED, "ssh://", "https://"] {
                    let key = format!("{wrong_rules}.{rule}");
                    git_in(&root, &["config", "--add", &key, prefix]);
                }
            }
        }
    };
    let redirected = || {
        git_in(&harness.root, &["ls-remote", "--get-url", VERIFIED])
            == wrong_remote_dir.replace('\\', "/")
    };

    let on_push = redirect.clone();
    lock(&harness.engine.state).notify = Arc::new(move |notification| {
        if let Notification::GitActionProgress(progress) = notification
            && progress.phase == hoshi_core::GitActionPhase::Pushing
        {
            on_push();
        }
    });
    let result = harness
        .engine
        .run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        )
        .unwrap();
    assert!(redirected());
    assert_eq!(result.pushed.as_deref(), Some("fix/action"));
    assert_eq!(
        git::branch_tip(&real_remote_dir, "fix/action").as_deref(),
        Some(action_tip.as_str())
    );
    assert!(git::branch_tip(&wrong_remote_dir, "fix/action").is_none());

    git_in(&harness.root, &["config", "--remove-section", &wrong_rules]);
    git_in(&harness.root, &["switch", "-c", "fix/tool"]);
    git_in(
        &harness.root,
        &["commit", "--allow-empty", "-m", "fix: tool"],
    );
    let tool_tip = git_in(&harness.root, &["rev-parse", "HEAD"]);
    assert!(!redirected());
    forge.on_next_lookup(redirect);
    pull_request_tool::create_pull_request(
        &Arc::downgrade(&harness.engine.state),
        "t",
        &serde_json::json!({ "title": "Fix tool", "description": "Done" }),
    )
    .unwrap();
    assert!(redirected());
    assert_eq!(
        git::branch_tip(&real_remote_dir, "fix/tool").as_deref(),
        Some(tool_tip.as_str())
    );
    assert!(git::branch_tip(&wrong_remote_dir, "fix/tool").is_none());
    assert_eq!(forge.opened_in.lock().unwrap().len(), 2);

    git_in(&harness.root, &["config", "--remove-section", &wrong_rules]);
    git_in(&harness.root, &["switch", "-c", "fix/moved"]);
    let root = harness.root.clone();
    forge.on_next_lookup(move || {
        git_in(&root, &["remote", "set-url", "origin", "acme:b.git"]);
    });
    pull_request_tool::create_pull_request(
        &Arc::downgrade(&harness.engine.state),
        "t",
        &serde_json::json!({ "title": "Fix moved", "description": "Done" }),
    )
    .unwrap_err();
    assert!(git::branch_tip(&real_remote_dir, "fix/moved").is_none());
    assert_eq!(forge.opened_in.lock().unwrap().len(), 2);
}

#[test]
fn pull_request_publishing_keeps_origin_settings_and_records_the_commit_it_pushed() {
    let remote = scratch_dir("engine-publish-settings-remote");
    let remote_dir = remote.to_string_lossy().into_owned();
    git_in(&remote_dir, &["init", "--bare"]);
    let repo = git::tests::temp_repository("engine-publish-settings");
    let repo_dir = repo.to_string_lossy().into_owned();
    let url = "ssh://git@bitbucket.org/acme/a.git";
    git_in(&repo_dir, &["remote", "add", "origin", url]);
    let target = remote_dir.replace('\\', "/");
    let ssh = format!("sh -c 'exec git-receive-pack \"{target}\"' _");
    let hooks = repo.join("test-hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for (key, value) in [
        ("core.sshCommand", ssh.as_str()),
        ("core.hooksPath", &hooks.to_string_lossy()),
        ("remote.origin.lfspushurl", "https://lfs.example.com/push=1"),
    ] {
        git_in(&repo_dir, &["config", key, value]);
    }
    std::fs::write(
        repo.join(".lfsconfig"),
        "[remote \"origin\"]\n\tlfsurl = https://lfs.example.com/shared\n",
    )
    .unwrap();
    // Runs once git chose what to push: notes what Git LFS would read, then moves the branch.
    let hook = hooks.join("pre-push");
    std::fs::write(
        &hook,
        "#!/bin/sh\n\
         root=$(git rev-parse --show-toplevel)\n\
         git config \"remote.$1.lfsurl\" > \"$root/seen.txt\"\n\
         git config \"remote.$1.lfspushurl\" >> \"$root/seen.txt\"\n\
         git commit --quiet --allow-empty -m later\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let harness = Harness::new(
        "publish-settings",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "a")
    });
    let seen = Path::new(&harness.root).join("seen.txt");
    let change_settings = {
        let root = harness.root.clone();
        move |endpoint: &str| {
            git_in(&root, &["config", "remote.origin.lfspushurl", endpoint]);
        }
    };
    let on_push = change_settings.clone();
    lock(&harness.engine.state).notify = Arc::new(move |notification| {
        if let Notification::GitActionProgress(progress) = notification
            && progress.phase == hoshi_core::GitActionPhase::Pushing
        {
            on_push("https://lfs.example.com/moved");
        }
    });
    let start = |branch: &str| {
        let _ = std::fs::remove_file(&seen);
        git_in(&harness.root, &["switch", "-c", branch]);
        git_in(&harness.root, &["commit", "--allow-empty", "-m", "fix"]);
        git_in(&harness.root, &["rev-parse", "HEAD"])
    };
    let check = |branch: &str, tip: &str| {
        let noted = std::fs::read_to_string(&seen).unwrap();
        assert_eq!(
            noted.lines().collect::<Vec<_>>(),
            [
                "https://lfs.example.com/shared",
                "https://lfs.example.com/push=1"
            ]
        );
        assert_eq!(git::branch_tip(&remote_dir, branch).as_deref(), Some(tip));
        let tracked = format!("refs/remotes/origin/{branch}");
        assert_eq!(git_in(&harness.root, &["rev-parse", &tracked]), tip);
        let status = source_control::status(&harness.root).unwrap();
        assert!(status.has_upstream);
        assert_eq!((status.ahead, status.behind), (1, 0));
    };

    let action_tip = start("fix/action");
    harness
        .engine
        .run_git_action(
            "t",
            &GitActionRequest {
                action: GitAction::CreatePullRequest,
                message: None,
                paths: None,
                new_branch: false,
                draft: false,
            },
        )
        .unwrap();
    check("fix/action", &action_tip);

    change_settings("https://lfs.example.com/push=1");
    git_in(&harness.root, &["add", ".lfsconfig"]);
    let tool_tip = start("fix/tool");
    std::fs::remove_file(Path::new(&harness.root).join(".lfsconfig")).unwrap();
    forge.on_next_lookup(move || change_settings("https://lfs.example.com/moved"));
    pull_request_tool::create_pull_request(
        &Arc::downgrade(&harness.engine.state),
        "t",
        &serde_json::json!({ "title": "Fix tool", "description": "Done" }),
    )
    .unwrap();
    check("fix/tool", &tool_tip);
    assert_eq!(forge.opened_in.lock().unwrap().len(), 2);
}

#[test]
fn bitbucket_writes_fail_when_origin_config_is_corrupt_while_reads_stay_available() {
    let repo = git::tests::temp_repository("engine-bitbucket-corrupt-write");
    let config_path = repo.join(".git").join("config");
    let repo_dir = repo.to_string_lossy().into_owned();
    git_in(
        &repo_dir,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    git_in(&repo_dir, &["switch", "-c", "fix/login"]);
    let harness = Harness::new(
        "bitbucket-corrupt-write",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(FakeBitbucket::default());
    forge
        .opened
        .lock()
        .unwrap()
        .push(hoshi_forge::NewPullRequest {
            head: "fix/login".into(),
            base: "main".into(),
            title: "Fix the login".into(),
            body: String::new(),
            draft: false,
        });
    *forge.detail.lock().unwrap() = Some(PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "12".into(),
        repository: "acme/shop".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: vec![hoshi_core::MergeMethod::Squash],
        can_edit: true,
        body: "Done.".into(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: Vec::new(),
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    });
    harness.engine.set_forges(vec![forge.clone()]);
    harness
        .engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: "t".into(),
            access_mode: hoshi_core::AccessMode::FullAccess,
            plan_mode: false,
        })
        .unwrap();
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    lock(&harness.engine.state).watcher = None;

    let state = Arc::downgrade(&harness.engine.state);
    let call = |tool: &str, arguments: serde_json::Value| {
        bitbucket_tools::call(&state, "t", tool, &arguments)
    };
    assert_eq!(
        call("pull_request_read", serde_json::json!({})).unwrap()["number"],
        12
    );

    let original_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "[broken\n").unwrap();

    assert_eq!(
        call("pull_request_read", serde_json::json!({ "number": 12 })).unwrap()["number"],
        12
    );
    assert!(
        call(
            "pull_request_act",
            serde_json::json!({ "action": "comment", "body": "Hi", "number": 12 }),
        )
        .unwrap_err()
        .contains("failed to read the repository's `origin`")
    );
    assert!(
        call("pipeline_rerun", serde_json::json!({ "number": 12 }))
            .unwrap_err()
            .contains("failed to read the repository's `origin`")
    );
    assert!(forge.acted.lock().unwrap().is_empty());

    std::fs::write(&config_path, &original_config).unwrap();
    call(
        "pull_request_act",
        serde_json::json!({ "action": "comment", "body": "Hi", "number": 12 }),
    )
    .unwrap();
    assert_eq!(forge.acted.lock().unwrap().len(), 1);
}

#[test]
fn pending_pr_wake_is_dropped_when_origin_changes_before_turn_ends() {
    let repo = git::tests::temp_repository("engine-wake-origin-change");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/old.git",
        ],
    );
    let harness = Harness::new(
        "wake-origin-change",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "old")
    });
    lock(&harness.engine.state).watcher = None;

    harness.send("t", "m1", "work");
    harness.wait_for(|event| match event {
        Event::TurnStarted { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    lock(&harness.engine.state).pending_wakes.insert(
        "t".into(),
        vec![Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 12,
                ..Default::default()
            },
            text: "old repo check failed".into(),
        }],
    );

    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/new.git",
        ],
    );
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);

    wait_until(|| {
        let state = lock(&harness.engine.state);
        !state.pending_wakes.contains_key("t")
            && state
                .repositories
                .get("p")
                .is_some_and(|repo| repo.name == "new")
    });
    assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
    assert!(harness.thread("t").active_turn_id.is_none());
}

#[test]
fn superseded_origin_failure_is_discarded_and_expired_failure_retries() {
    let repo = git::tests::temp_repository("engine-origin-failure-order");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let harness = Harness::new(
        "origin-failure-order",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    lock(&harness.engine.state).watcher = None;

    let (older_gen, newer_gen) = {
        let mut state = lock(&harness.engine.state);
        (
            state.next_origin_generation(),
            state.next_origin_generation(),
        )
    };
    let snapshot = state::read_origin_snapshot(&harness.root).unwrap();
    {
        let mut state = lock(&harness.engine.state);
        assert_eq!(
            state.record_origin_read("p", newer_gen, snapshot),
            state::OriginRecord::Fresh
        );
        state.record_origin_failure(
            "p",
            older_gen,
            state::OriginFailure::for_root(&harness.root, None),
        );
        assert!(!state.has_origin_failure_for_thread("t"));
    }

    // A read that finds nothing new still advances generation,
    // so a delayed failure from an intermediate read is discarded.
    let (mid_failure_gen, fresh_success_gen) = {
        let mut state = lock(&harness.engine.state);
        (
            state.next_origin_generation(),
            state.next_origin_generation(),
        )
    };
    let fresh_success = state::read_origin_snapshot(&harness.root).unwrap();
    {
        let mut state = lock(&harness.engine.state);
        assert_eq!(
            state.record_origin_read("p", fresh_success_gen, fresh_success),
            state::OriginRecord::Fresh
        );
        state.record_origin_failure(
            "p",
            mid_failure_gen,
            state::OriginFailure::for_root(&harness.root, None),
        );
        assert!(!state.has_origin_failure_for_thread("t"));
    }

    // An older successful read cannot clear a newer recorded failure.
    let (stale_success_gen, newer_failure_gen) = {
        let mut state = lock(&harness.engine.state);
        (
            state.next_origin_generation(),
            state.next_origin_generation(),
        )
    };
    let stale_success = state::read_origin_snapshot(&harness.root).unwrap();
    {
        let mut state = lock(&harness.engine.state);
        state.record_origin_failure(
            "p",
            newer_failure_gen,
            state::OriginFailure::for_root(&harness.root, None),
        );
        assert!(state.has_origin_failure_for_thread("t"));
        assert_eq!(
            state.record_origin_read("p", stale_success_gen, stale_success),
            state::OriginRecord::Superseded
        );
        assert!(state.has_origin_failure_for_thread("t"));
    }

    // An expired failure still triggers a real retry even when the cached snapshot is fresh.
    {
        let mut state = lock(&harness.engine.state);
        let generation = state.next_origin_generation();
        state.record_origin_failure(
            "p",
            generation,
            state::OriginFailure::expired(&harness.root, None),
        );
        assert!(state.has_origin_failure_for_thread("t"));
    }
    refresh_project_origin(&harness.engine.state, "p", false);
    assert!(!lock(&harness.engine.state).has_origin_failure_for_thread("t"));
}

#[test]
fn pending_origin_refresh_holds_worktree_completion_and_new_watch_wakes() {
    let repo = git::tests::temp_repository("engine-wake-origin-hold");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/old.git",
        ],
    );
    let harness = Harness::new(
        "wake-origin-hold",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "old")
    });
    lock(&harness.engine.state).watcher = None;

    let pr = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/login".into(),
        base: "main".into(),
        title: "Work".into(),
        body: String::new(),
        draft: false,
    });
    let detail = |state: hoshi_core::ChecksState| PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "12".into(),
        repository: "acme/old".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: vec![hoshi_core::PullRequestCheck {
            name: "lint".into(),
            state,
            skipped: false,
            url: None,
        }],
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    };
    {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.record(
            "t",
            ForgeKind::Bitbucket,
            Ok(Some(pr.clone())),
            false,
            Instant::now(),
            chrono::Utc::now(),
        );
        state.watch_pull_request("t").unwrap();
        state.observe_watch(
            "t",
            ForgeKind::Bitbucket,
            &pr,
            &detail(hoshi_core::ChecksState::Pending),
            Some("ana".into()),
        );
        state.pending_worktree_checks.insert(
            "t".into(),
            PendingWorktreeCheck {
                turn_id: "turn-1".into(),
                compacts_when_idle: false,
                held: Vec::new(),
            },
        );
        state.pending_origin_wakes.insert("t".into(), 1);
        state.pending_wakes.insert(
            "t".into(),
            vec![Wake {
                update: hoshi_core::PullRequestUpdate {
                    number: 12,
                    ..Default::default()
                },
                text: "old pending wake".into(),
            }],
        );
    }

    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://bitbucket.org/acme/new.git",
        ],
    );

    // 1. Worktree check finishing during the delayed origin refresh must not deliver the wake.
    lock(&harness.engine.state).finish_pending_worktree_check("t", "turn-1");
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(lock(&harness.engine.state).pending_wakes.contains_key("t"));

    // 2. A new watch update arriving during the delayed origin refresh must also be held, not bypass.
    lock(&harness.engine.state).observe_watch(
        "t",
        ForgeKind::Bitbucket,
        &pr,
        &detail(hoshi_core::ChecksState::Failing),
        Some("ana".into()),
    );
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert_eq!(lock(&harness.engine.state).pending_wakes["t"].len(), 2);

    // 3. Once the origin refresh completes, stale wakes from the old repository are dropped.
    refresh_thread_origin(&harness.engine.state, "t");
    {
        let mut state = lock(&harness.engine.state);
        state.finish_pending_origin_wake("t");
        state.deliver_pending_wakes("t");
    }
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(!lock(&harness.engine.state).pending_wakes.contains_key("t"));
    assert_eq!(
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .map(|repo| repo.name.as_str()),
        Some("new")
    );
}

#[test]
fn older_forced_origin_read_cannot_overwrite_newer_forced_read() {
    let repo = git::tests::temp_repository("engine-origin-forced-order");
    let config_path = repo.join(".git").join("config");
    git_in(
        &repo.to_string_lossy(),
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/aaaa.git",
        ],
    );
    let harness = Harness::new(
        "origin-forced-order",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "aaaa")
    });
    lock(&harness.engine.state).watcher = None;

    let modified = std::fs::metadata(&config_path).unwrap().modified().unwrap();
    let older_gen = lock(&harness.engine.state).next_origin_generation();
    let older_snapshot = state::read_origin_snapshot(&harness.root).unwrap();

    let config = std::fs::read_to_string(&config_path).unwrap();
    let updated = config.replace("aaaa.git", "bbbb.git");
    assert_eq!(config.len(), updated.len());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&config_path)
        .unwrap();
    std::io::Write::write_all(&mut &file, updated.as_bytes()).unwrap();
    file.set_modified(modified).unwrap();
    drop(file);

    let newer_gen = lock(&harness.engine.state).next_origin_generation();
    let newer_snapshot = state::read_origin_snapshot(&harness.root).unwrap();

    let mut state = lock(&harness.engine.state);
    assert_eq!(
        state.record_origin_read("p", newer_gen, newer_snapshot),
        state::OriginRecord::Updated
    );
    assert_eq!(
        state.repositories.get("p").map(|repo| repo.name.as_str()),
        Some("bbbb")
    );
    assert_eq!(
        state.record_origin_read("p", older_gen, older_snapshot),
        state::OriginRecord::Superseded
    );
    assert_eq!(
        state.repositories.get("p").map(|repo| repo.name.as_str()),
        Some("bbbb")
    );
}

#[test]
fn startup_with_changed_origin_clears_watch_only_thread_without_cached_pr() {
    let repo = git::tests::temp_repository("engine-startup-watch-only");
    let root = dunce::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let data_dir = scratch_dir("startup-watch-only-data");
    let database = data_dir.join("state.sqlite");

    let engine =
        Engine::from_store(Store::open(&database).unwrap(), &data_dir, Arc::new(|_| {})).unwrap();
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Repo".into(),
            workspace_root: root.clone(),
        })
        .unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t".into(),
            project_id: Some("p".into()),
            title: "t".into(),
            provider: hoshi_core::DEFAULT_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: hoshi_core::AccessMode::FullAccess,
            plan_mode: false,
            workspace: ThreadWorkspace::Local,
        })
        .unwrap();
    wait_until(|| lock(&engine.state).origins_read.contains_key("p"));
    lock(&engine.state)
        .store
        .save_pull_request_watch("t", &hoshi_core::PullRequestWatch::default())
        .unwrap();
    drop(engine);

    git_in(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/new.git",
        ],
    );
    let restarted =
        Engine::from_store(Store::open(&database).unwrap(), &data_dir, Arc::new(|_| {})).unwrap();
    wait_until(|| {
        lock(&restarted.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "new")
    });
    let state = lock(&restarted.state);
    assert!(state.watches.is_empty());
    assert!(state.store.pull_request_watches().unwrap().is_empty());
}

#[test]
fn startup_keeps_watch_only_thread_when_saved_repository_matches() {
    let repo = git::tests::temp_repository("engine-startup-watch-keep");
    let root = dunce::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    git_in(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let data_dir = scratch_dir("startup-watch-keep-data");
    let database = data_dir.join("state.sqlite");

    let engine =
        Engine::from_store(Store::open(&database).unwrap(), &data_dir, Arc::new(|_| {})).unwrap();
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Repo".into(),
            workspace_root: root,
        })
        .unwrap();
    for id in ["same", "other"] {
        engine
            .dispatch(Command::ThreadCreate {
                thread_id: id.into(),
                project_id: Some("p".into()),
                title: id.into(),
                provider: hoshi_core::DEFAULT_PROVIDER.into(),
                model: None,
                effort: None,
                fast_mode: false,
                ultracode: false,
                access_mode: hoshi_core::AccessMode::FullAccess,
                plan_mode: false,
                workspace: ThreadWorkspace::Local,
            })
            .unwrap();
    }
    wait_until(|| lock(&engine.state).repositories.contains_key("p"));
    let matching_repo = lock(&engine.state).repositories["p"].clone();
    let other_repo = RepositoryRef {
        name: "other".into(),
        ..matching_repo.clone()
    };
    {
        let mut state = lock(&engine.state);
        state
            .store
            .save_pull_request_watch(
                "same",
                &hoshi_core::PullRequestWatch {
                    number: 12,
                    repository: Some(pull_request_watch::repository_key(&matching_repo)),
                    ..hoshi_core::PullRequestWatch::default()
                },
            )
            .unwrap();
        state
            .store
            .save_pull_request_watch(
                "other",
                &hoshi_core::PullRequestWatch {
                    number: 13,
                    repository: Some(pull_request_watch::repository_key(&other_repo)),
                    ..hoshi_core::PullRequestWatch::default()
                },
            )
            .unwrap();
    }
    drop(engine);

    let restarted =
        Engine::from_store(Store::open(&database).unwrap(), &data_dir, Arc::new(|_| {})).unwrap();
    wait_until(|| lock(&restarted.state).repositories.contains_key("p"));
    let state = lock(&restarted.state);
    assert!(state.watches.contains_key("same"));
    assert!(!state.watches.contains_key("other"));
}

/// A thread on Bitbucket's `acme/shop` with full access, and a way to move its `origin`.
fn bitbucket_harness(name: &str) -> (Harness, Arc<FakeBitbucket>) {
    let repo = git::tests::temp_repository(&format!("engine-{name}"));
    let url = "https://bitbucket.org/acme/shop.git";
    let dir = repo.to_string_lossy().into_owned();
    git_in(&dir, &["remote", "add", "origin", url]);
    let harness = Harness::new(name, repo, Store::open_in_memory().unwrap(), Vec::new());
    wait_until(|| {
        lock(&harness.engine.state)
            .repositories
            .get("p")
            .is_some_and(|repo| repo.name == "shop")
    });
    lock(&harness.engine.state).watcher = None;
    harness
        .engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: "t".into(),
            access_mode: hoshi_core::AccessMode::FullAccess,
            plan_mode: false,
        })
        .unwrap();
    let forge = Arc::new(FakeBitbucket::default());
    forge
        .opened
        .lock()
        .unwrap()
        .push(hoshi_forge::NewPullRequest {
            head: "fix/login".into(),
            base: "main".into(),
            title: "Fix the login".into(),
            body: String::new(),
            draft: false,
        });
    harness.engine.set_forges(vec![forge.clone()]);
    (harness, forge)
}

fn bitbucket_detail() -> PullRequestDetail {
    PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "12".into(),
        repository: "acme/shop".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: vec![hoshi_core::MergeMethod::Squash],
        can_edit: true,
        body: "Done.".into(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: Vec::new(),
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    }
}

fn move_origin(harness: &Harness, repository: &str) {
    let url = format!("https://bitbucket.org/acme/{repository}.git");
    git_in(&harness.root, &["remote", "set-url", "origin", &url]);
    refresh_project_origin(&harness.engine.state, "p", false);
}

#[test]
fn an_agent_writes_to_a_moved_origin_only_once_it_reads_there() {
    let (harness, forge) = bitbucket_harness("moved-origin-writes");
    *forge.detail.lock().unwrap() = Some(bitbucket_detail());
    let weak = Arc::downgrade(&harness.engine.state);
    let call = |tool: &str, mut arguments: serde_json::Value| {
        arguments["number"] = serde_json::json!(12);
        bitbucket_tools::call(&weak, "t", tool, &arguments)
    };
    let comment = || {
        call(
            "pull_request_act",
            serde_json::json!({ "action": "comment", "body": "Hi" }),
        )
    };
    let create = || {
        let arguments = serde_json::json!({ "title": "Fix", "description": "Done" });
        pull_request_tool::create_pull_request(&weak, "t", &arguments)
    };
    let refused = || {
        for (tool, arguments) in [
            (
                "pull_request_act",
                serde_json::json!({ "action": "comment", "body": "Hi" }),
            ),
            (
                "pull_request_act",
                serde_json::json!({ "action": "edit", "title": "New" }),
            ),
            (
                "pull_request_act",
                serde_json::json!({ "action": "approve", "head": "1234567890ab" }),
            ),
            (
                "pull_request_act",
                serde_json::json!({ "action": "merge", "head": "1234567890ab" }),
            ),
            ("pipeline_rerun", serde_json::json!({})),
        ] {
            let error = call(tool, arguments).unwrap_err();
            assert!(error.contains("moved from"), "{error}");
        }
        let error = create().unwrap_err();
        assert!(error.contains("moved from"), "{error}");
    };

    let restarted = || {
        let mut state = lock(&harness.engine.state);
        state.agent_repositories.clear();
        state.recover_from_restart();
    };

    move_origin(&harness, "store");
    refused();
    restarted();
    refused();
    assert!(forge.acted.lock().unwrap().is_empty());

    call("pull_request_read", serde_json::json!({})).unwrap();
    comment().unwrap();
    assert_eq!(forge.acted.lock().unwrap().len(), 1);
    restarted();
    let another = bitbucket_tools::call(
        &weak,
        "t",
        "pull_request_act",
        &serde_json::json!({ "number": 13, "action": "comment", "body": "Hi" }),
    )
    .unwrap_err();
    assert!(another.contains("haven't read #13"), "{another}");

    move_origin(&harness, "shop");
    refused();
    move_origin(&harness, "store");
    comment().unwrap();
    assert_eq!(forge.acted.lock().unwrap().len(), 2);

    move_origin(&harness, "market");
    refused();
    let nothing_there =
        bitbucket_tools::call(&weak, "t", "pull_request_read", &serde_json::json!({})).unwrap_err();
    assert!(nothing_there.contains("acme/market"), "{nothing_there}");
    let error = create().unwrap_err();
    assert!(error.contains("is the base branch"), "{error}");
    let unread = comment().unwrap_err();
    assert!(unread.contains("haven't read #12"), "{unread}");
}

/// Watches #12 on thread "t", and tells it how its check goes when asked.
fn watched_checks(harness: &Harness) -> impl Fn(&Harness, hoshi_core::ChecksState) + use<> {
    let pr = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/login".into(),
        base: "main".into(),
        title: "Work".into(),
        body: String::new(),
        draft: false,
    });
    let observe = move |harness: &Harness, checks| {
        let detail = PullRequestDetail {
            checks: vec![hoshi_core::PullRequestCheck {
                name: "lint".into(),
                state: checks,
                skipped: false,
                url: None,
            }],
            ..bitbucket_detail()
        };
        lock(&harness.engine.state).observe_watch(
            "t",
            ForgeKind::Bitbucket,
            &pr,
            &detail,
            Some("ana".into()),
        );
    };
    harness
        .engine
        .set_pull_request_link(
            "t",
            Some("https://bitbucket.org/acme/shop/pull-requests/12"),
        )
        .unwrap();
    lock(&harness.engine.state).watch_pull_request("t").unwrap();
    observe(harness, hoshi_core::ChecksState::Pending);
    observe
}

/// Has a check of a watched pull request fail while `origin` can't be read.
fn failed_check_while_origin_is_unread(harness: &Harness) -> impl Fn(&Harness) + use<> {
    let observe = watched_checks(harness);
    {
        let mut state = lock(&harness.engine.state);
        let generation = state.next_origin_generation();
        state.record_origin_failure(
            "p",
            generation,
            state::OriginFailure::for_root(&harness.root, None),
        );
    }
    let fail = move |harness: &Harness| observe(harness, hoshi_core::ChecksState::Failing);
    fail(harness);
    fail
}

/// A store that records no event.
fn rejecting_store(path: &Path) -> Store {
    let store = Store::open(path).unwrap();
    let reject = "CREATE TRIGGER reject_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'rejected'); END;";
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(reject)
        .unwrap();
    store
}

#[test]
fn a_saved_detail_goes_with_the_pull_request_it_was_of() {
    let (harness, _forge) = bitbucket_harness("orphaned-detail");
    let mut state = lock(&harness.engine.state);
    state.commit_branch_read("t", Some("fix/login".into()));
    let (forge, repository) = state.project_forge("t").unwrap();
    let job = PullRequestJob {
        thread_id: "t".into(),
        source: PullRequestSource::Branch("fix/login".into()),
        repository,
        forge,
    };
    let opened = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/login".into(),
        base: "main".into(),
        title: "Work".into(),
        body: String::new(),
        draft: false,
    });
    state.record_pull_request(&job, Ok(Some(opened)));
    let saved = hoshi_store::CachedPullRequestDetail {
        thread_id: "t".into(),
        number: 12,
        version: "2026-11-09T12:00:00Z".into(),
        detail: bitbucket_detail(),
    };
    state.store.save_pull_request_detail(&saved).unwrap();

    state.record_pull_request(&job, Ok(None));
    assert!(state.store.pull_request_details().unwrap().is_empty());
}

fn told_checks(harness: &Harness) -> Vec<String> {
    let watches = lock(&harness.engine.state).store.pull_request_watches();
    watches.unwrap().remove(0).1.failed_checks
}

/// The next read of `origin` isn't put off by the one that failed.
fn expire_origin_failure(harness: &Harness) {
    let mut state = lock(&harness.engine.state);
    let generation = state.next_origin_generation();
    state.record_origin_failure(
        "p",
        generation,
        state::OriginFailure::expired(&harness.root, None),
    );
}

#[test]
fn pull_request_news_waits_until_a_failed_origin_read_succeeds() {
    let (harness, _forge) = bitbucket_harness("unread-origin-news");
    let _ = failed_check_while_origin_is_unread(&harness);
    {
        let mut state = lock(&harness.engine.state);
        state.deliver_pending_wakes("t");
        assert!(state.pending_wakes.contains_key("t"));
        assert!(state.projects_to_sync().contains("p"));
    }
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(told_checks(&harness).is_empty());

    expire_origin_failure(&harness);
    lock(&harness.engine.state).wake_sync();
    turn_started(&harness);
    assert!(prompts(&harness.adapter)[0].contains("lint"));
    assert!(!lock(&harness.engine.state).pending_wakes.contains_key("t"));
    assert_eq!(told_checks(&harness), ["lint"]);
}

#[test]
fn a_watch_reads_no_checks_while_its_pull_request_cannot_be_read() {
    let (harness, _forge) = bitbucket_harness("watch-unread-summary");
    let _ = watched_checks(&harness);
    let mut state = lock(&harness.engine.state);
    let known = state.pull_requests.get("t").unwrap().clone();
    let mut due_after = |read| {
        state.watch_reads.remove("t");
        state.pull_requests.record(
            "t",
            ForgeKind::Bitbucket,
            read,
            true,
            Instant::now(),
            chrono::Utc::now(),
        );
        state.watch_due("t").is_some()
    };

    assert!(
        !due_after(Err(ForgeError::Unexpected("down".into()))),
        "the checks may be of a commit pushed since the last read"
    );
    assert!(due_after(Ok(Some(known))));
}

/// Leaves of the news and watches what a restart would.
fn forget_unsaved_news(harness: &Harness) {
    let mut state = lock(&harness.engine.state);
    state.pending_wakes.clear();
    state.watches = state
        .store
        .pull_request_watches()
        .unwrap()
        .into_iter()
        .collect();
    state.recovery = Default::default();
    state.recover_from_restart();
}

#[test]
fn a_watch_ends_only_once_the_news_that_ends_it_is_delivered() {
    let (harness, _forge) = bitbucket_harness("closed-news");
    let _ = failed_check_while_origin_is_unread(&harness);
    let closed = PullRequest {
        state: hoshi_core::PullRequestState::Closed,
        ..FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
            head: "fix/login".into(),
            base: "main".into(),
            title: "Work".into(),
            body: String::new(),
            draft: false,
        })
    };
    let observe = || {
        let mut state = lock(&harness.engine.state);
        let detail = bitbucket_detail();
        state.observe_watch("t", ForgeKind::Bitbucket, &closed, &detail, None);
        state.pending_wakes["t"].len()
    };
    assert_eq!(observe(), 2);
    assert_eq!(observe(), 2);
    forget_unsaved_news(&harness);
    assert!(harness.thread("t").watching_pull_request);
    assert_eq!(observe(), 1);

    expire_origin_failure(&harness);
    lock(&harness.engine.state).wake_sync();
    turn_started(&harness);
    assert!(prompts(&harness.adapter)[0].contains("was closed"));
    assert!(!harness.thread("t").watching_pull_request);
}

#[test]
fn news_that_could_not_be_recorded_stays_undelivered() {
    let (harness, _forge) = bitbucket_harness("unrecorded-news");
    let _ = failed_check_while_origin_is_unread(&harness);
    let path = harness.data_dir.join("rejected.sqlite");
    let failing = rejecting_store(&path);
    let original = std::mem::replace(&mut lock(&harness.engine.state).store, failing);
    expire_origin_failure(&harness);
    refresh_project_origin(&harness.engine.state, "p", false);
    {
        let mut state = lock(&harness.engine.state);
        state.store = original;
        assert!(state.pending_wakes.contains_key("t"));
    }
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(told_checks(&harness).is_empty());

    lock(&harness.engine.state).wake_sync();
    turn_started(&harness);
    assert_eq!(told_checks(&harness), ["lint"]);
}

#[test]
fn news_waits_for_origin_without_waiting_for_the_user() {
    let (harness, _forge) = bitbucket_harness("failed-turn-news");
    lock(&harness.engine.state).hold_queue("t");
    let _ = failed_check_while_origin_is_unread(&harness);
    assert!(!lock(&harness.engine.state).wakes_held("t"));

    expire_origin_failure(&harness);
    lock(&harness.engine.state).wake_sync();
    turn_started(&harness);
}

#[test]
fn news_of_a_repository_origin_just_left_starts_no_turn() {
    let (harness, _forge) = bitbucket_harness("news-of-left-origin");
    let observe = watched_checks(&harness);
    let store = "https://bitbucket.org/acme/store.git";
    git_in(&harness.root, &["remote", "set-url", "origin", store]);

    observe(&harness, hoshi_core::ChecksState::Failing);
    wait_until(|| {
        let state = lock(&harness.engine.state);
        state.repositories["p"].name == "store" && state.pending_origin_wakes.is_empty()
    });
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(lock(&harness.engine.state).pending_wakes.contains_key("t"));

    let shop = "https://bitbucket.org/acme/shop.git";
    git_in(&harness.root, &["remote", "set-url", "origin", shop]);
    lock(&harness.engine.state).wake_sync();
    turn_started(&harness);
}

fn set_origin(dir: &str, repository: &str) {
    let url = format!("https://bitbucket.org/acme/{repository}.git");
    git_in(dir, &["remote", "set-url", "origin", &url]);
}

/// Whether `change` is seen without asking git, in a project at `folder` of `repo`.
fn change_shows(repo: &Path, folder: &str, change: impl FnOnce(&str)) -> bool {
    let root = repo.join(folder);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.to_string_lossy().into_owned();
    let read = state::read_origin_snapshot(&root).unwrap();
    assert!(read.is_fresh(&root));
    change(&root);
    !read.is_fresh(&root)
}

#[test]
fn every_file_origin_can_come_from_is_followed() {
    let repo = git::tests::temp_repository("engine-followed-config");
    let dir = repo.to_string_lossy().into_owned();
    let rule = |name: &str| {
        let rule = "[url \"https://example.com/\"]\n\tinsteadOf = https://bitbucket.org/\n";
        std::fs::write(repo.join(name), rule).unwrap();
    };
    let shop = "https://bitbucket.org/acme/shop.git";
    git_in(&dir, &["remote", "add", "origin", shop]);
    for (name, condition) in [
        ("team.cfg", "include.path"),
        ("absent.cfg", "include.path"),
        ("branch.cfg", "includeIf.onbranch:fix/other.path"),
    ] {
        git_in(&dir, &["config", "--add", condition, &format!("../{name}")]);
    }
    std::fs::write(repo.join("team.cfg"), "").unwrap();
    rule("branch.cfg");
    // What a search from the project's folder up would take for the one git reads.
    std::fs::create_dir_all(repo.join("packages/app")).unwrap();
    std::fs::write(repo.join("packages/team.cfg"), "").unwrap();

    assert!(change_shows(&repo, "packages/app", |_| rule("absent.cfg")));
    std::fs::remove_file(repo.join("absent.cfg")).unwrap();
    assert!(change_shows(&repo, "packages/app", |_| rule("team.cfg")));
    std::fs::write(repo.join("team.cfg"), "").unwrap();
    assert!(change_shows(&repo, "", |root| {
        git_in(root, &["switch", "-c", "fix/other"]);
    }));
    // `git init` halfway: git still goes by the repository around it.
    let half_made = repo.join("packages/app/.git");
    std::fs::create_dir_all(&half_made).unwrap();
    std::fs::write(half_made.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(half_made.join("config"), "").unwrap();
    assert!(change_shows(&repo, "packages/app", |root| {
        git_in(root, &["init"]);
    }));
    let other = repo.join("other");
    std::fs::create_dir_all(&other).unwrap();
    git_in(&other.to_string_lossy(), &["init"]);
    assert!(change_shows(&repo, "packages/shared", |root| {
        let dot_git = Path::new(root).join(".git");
        std::fs::create_dir_all(&dot_git).unwrap();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(dot_git.join("commondir"), "../../../other/.git\n").unwrap();
        assert_eq!(
            git::read_common_dir(root).unwrap(),
            git::read_common_dir(&other.to_string_lossy()).unwrap()
        );
    }));
    assert!(!change_shows(&repo, "", |_| {}));
}

#[test]
fn a_project_folder_that_becomes_its_own_repository_leaves_the_one_around_it() {
    let repo = git::tests::temp_repository("engine-nested-repository");
    let dir = repo.to_string_lossy().into_owned();
    let shop = "https://bitbucket.org/acme/shop.git";
    git_in(&dir, &["remote", "add", "origin", shop]);
    let nested = repo.join("packages");
    std::fs::create_dir_all(&nested).unwrap();
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("nested-repository", nested, store, Vec::new());
    refresh_project_origin(&harness.engine.state, "p", false);
    assert_eq!(lock(&harness.engine.state).repositories["p"].name, "shop");

    git_in(&harness.root, &["init"]);
    let own = "https://bitbucket.org/acme/packages.git";
    git_in(&harness.root, &["remote", "add", "origin", own]);
    refresh_project_origin(&harness.engine.state, "p", false);
    let watcher = {
        let state = lock(&harness.engine.state);
        assert_eq!(state.repositories["p"].name, "packages");
        state.watcher.clone().unwrap()
    };
    let own = git::read_common_dir(&harness.root).unwrap().unwrap();
    let around = git::read_common_dir(&dir).unwrap().unwrap();
    let follows = || watcher.is_watching("p") && watcher.watched_dir("p").as_ref() == Some(&own);
    wait_until(follows);
    set_origin(&harness.root, "market");
    wait_until(|| lock(&harness.engine.state).repositories["p"].name == "market");

    // A watch asked for before the move ends after it, and one that failed is tried again.
    start_watching(&harness.engine.state, "p", Some(around.clone()));
    wait_until(follows);
    watcher.watch("p", around);
    refresh_project_origin(&harness.engine.state, "p", true);
    wait_until(follows);
    watcher.unwatch("p");
    refresh_project_origin(&harness.engine.state, "p", true);
    wait_until(follows);
}

/// Moves `origin` to `acme/<repository>`, of a name as long, leaving no trace in the file's
/// size or date.
fn move_origin_unseen(root: &str, from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let path = Path::new(root).join(".git").join("config");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let config = std::fs::read_to_string(&path).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    let moved = config.replace(&format!("acme/{from}.git"), &format!("acme/{to}.git"));
    std::io::Write::write_all(&mut &file, moved.as_bytes()).unwrap();
    file.set_modified(modified).unwrap();
}

#[test]
fn an_agent_writes_only_after_git_itself_confirms_origin() {
    let (harness, forge) = bitbucket_harness("unseen-move");
    let weak = Arc::downgrade(&harness.engine.state);
    let comment = || {
        let arguments = serde_json::json!({ "number": 12, "action": "comment", "body": "Hi" });
        bitbucket_tools::call(&weak, "t", "pull_request_act", &arguments)
    };
    comment().unwrap();
    move_origin_unseen(&harness.root, "shop", "mall");
    assert!(!lock(&harness.engine.state).origin_is_stale("t"));

    let error = comment().unwrap_err();
    assert!(error.contains("moved from"), "{error}");
    let arguments = serde_json::json!({ "title": "Fix", "description": "Done" });
    move_origin(&harness, "shop");
    move_origin_unseen(&harness.root, "shop", "mall");
    let error = pull_request_tool::create_pull_request(&weak, "t", &arguments).unwrap_err();
    assert!(error.contains("moved from"), "{error}");
    assert_eq!(forge.acted.lock().unwrap().len(), 1);
}

#[test]
fn an_origin_that_keeps_changing_blocks_writes_until_the_next_read() {
    let (harness, forge) = bitbucket_harness("unsettled-origin");
    let reads = AtomicUsize::new(0);
    refresh_origin_with(&harness.engine.state, "p", true, |root| {
        let read = state::read_origin_snapshot(root);
        let change = format!("change{}", reads.fetch_add(1, Ordering::SeqCst));
        git_in(root, &["config", &format!("hoshi.{change}"), &change]);
        read
    });
    assert_eq!(reads.load(Ordering::SeqCst), state::ORIGIN_TRIES);
    {
        let state = lock(&harness.engine.state);
        assert!(state.has_origin_failure_for_thread("t"));
        assert!(bitbucket_tools::refuse_unread_origin(&state, "t").is_err());
    }
    let comment = serde_json::json!({ "number": 12, "action": "comment", "body": "Hi" });
    let weak = Arc::downgrade(&harness.engine.state);
    bitbucket_tools::call(&weak, "t", "pull_request_act", &comment).unwrap();
    assert!(!lock(&harness.engine.state).has_origin_failure_for_thread("t"));
    assert_eq!(forge.acted.lock().unwrap().len(), 1);
}

fn comment_on_12(harness: &Harness, thread_id: &str) -> Result<serde_json::Value, String> {
    let weak = Arc::downgrade(&harness.engine.state);
    let arguments = serde_json::json!({ "number": 12, "action": "comment", "body": "Hi" });
    bitbucket_tools::call(&weak, thread_id, "pull_request_act", &arguments)
}

#[test]
fn a_read_that_ends_after_a_rewind_gives_the_agent_no_say() {
    let (harness, forge) = bitbucket_harness("late-read");
    *forge.detail.lock().unwrap() = Some(bitbucket_detail());
    let weak = Arc::downgrade(&harness.engine.state);
    harness.send("t", "m1", "read #12");
    turn_started(&harness);
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    move_origin(&harness, "store");

    let engine = harness.engine.state.clone();
    forge.on_next_lookup(move || {
        let mut state = lock(&engine);
        let rewind = Command::ThreadRewind {
            thread_id: "t".into(),
            message_id: "m1".into(),
            rewind: hoshi_core::Rewind::Start,
        };
        state.decide_and_commit(rewind).unwrap();
    });
    let read = serde_json::json!({ "number": 12 });
    bitbucket_tools::call(&weak, "t", "pull_request_read", &read).unwrap();
    let error = comment_on_12(&harness, "t").unwrap_err();
    assert!(error.contains("moved from"), "{error}");

    bitbucket_tools::call(&weak, "t", "pull_request_read", &read).unwrap();
    comment_on_12(&harness, "t").unwrap();
}

#[test]
fn a_thread_that_ran_knows_its_repository_after_a_restart() {
    let (harness, forge) = bitbucket_harness("known-after-restart");
    harness.send("t", "m1", "comment on #12");
    turn_started(&harness);
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    {
        let mut state = lock(&harness.engine.state);
        state.agent_repositories.clear();
        state.repositories.clear();
        state.origins_read.clear();
        state.recover_from_restart();
    }

    move_origin(&harness, "store");
    let error = comment_on_12(&harness, "t").unwrap_err();
    assert!(error.contains("moved from"), "{error}");
    assert!(forge.acted.lock().unwrap().is_empty());
}

#[test]
fn an_agent_told_by_one_from_before_origin_moved_reads_first() {
    let (harness, _forge) = bitbucket_harness("told-by-another");
    let weak = Arc::downgrade(&harness.engine.state);
    let call = |caller: &str, tool: &str, arguments: serde_json::Value| {
        lock(&harness.engine.state)
            .call_tool(caller, tool, &arguments)
            .unwrap()
    };
    let refused = |thread_id: &str| {
        let state = lock(&harness.engine.state);
        let error = state
            .refuse_unread(thread_id, &state.repositories["p"], Some(12))
            .unwrap_err();
        assert!(error.contains("#12") || error.contains("moved"), "{error}");
    };
    lock(&harness.engine.state).agent_starts("t");
    move_origin(&harness, "store");
    for id in ["told", "reader", "waiter", "apart"] {
        harness.create_thread(id, ThreadWorkspace::Local).unwrap();
        let mut state = lock(&harness.engine.state);
        state.agent_starts(id);
        state
            .refuse_unread(id, &state.repositories["p"], Some(12))
            .unwrap();
    }

    let message = serde_json::json!({ "threadId": "told", "message": "merge #12" });
    call("t", "thread_send", message);
    refused("told");
    let of_t = serde_json::json!({ "threadId": "t" });
    call("reader", "thread_read", of_t.clone());
    refused("reader");
    thread_tools::wait_for_thread(&weak, "waiter", &of_t).unwrap();
    refused("waiter");

    harness.send("t", "m1", "have #12 merged");
    let task = delegate(&harness, serde_json::json!({ "task": "merge #12" }));
    refused(task["taskId"].as_str().unwrap());
    let launched = thread_launch::launch_threads(
        &weak,
        "t",
        &serde_json::json!({ "threads": [{ "title": "Merge", "prompt": "merge #12" }] }),
    )
    .unwrap();
    refused(launched["threads"][0]["threadId"].as_str().unwrap());

    let state = lock(&harness.engine.state);
    state
        .refuse_unread("apart", &state.repositories["p"], Some(12))
        .unwrap();
}

#[test]
fn numbers_from_another_repository_take_back_what_an_agent_had_read() {
    let (harness, _forge) = bitbucket_harness("mixed-numbers");
    let threads = ["old", "moved", "reader"];
    for id in threads {
        harness.create_thread(id, ThreadWorkspace::Local).unwrap();
    }
    let mut state = lock(&harness.engine.state);
    let shop = state.repositories["p"].clone();
    let store = hoshi_forge::RepositoryRef {
        name: "store".into(),
        ..shop.clone()
    };
    let read = |state: &mut State, id: &str, repository, number| {
        let asked = state.agent_moment(id);
        state.agent_read(id, &asked, repository, number);
    };
    read(&mut state, "old", &shop, Some(12));
    read(&mut state, "moved", &shop, Some(12));
    read(&mut state, "moved", &store, Some(12));
    state.refuse_unread("moved", &store, Some(12)).unwrap();

    state.agent_told("old", "moved");
    for number in [Some(12), None] {
        state.refuse_unread("moved", &store, number).unwrap_err();
    }
    read(&mut state, "moved", &store, None);
    state.refuse_unread("moved", &store, None).unwrap();
    state.refuse_unread("moved", &store, Some(12)).unwrap_err();

    read(&mut state, "moved", &store, Some(12));
    read(&mut state, "reader", &shop, None);
    read(&mut state, "reader", &store, Some(13));
    state.agent_told("moved", "reader");
    state.refuse_unread("reader", &store, Some(13)).unwrap();
    state.agent_read_thread("moved", "reader");
    for number in [Some(12), Some(13), None] {
        state.refuse_unread("reader", &store, number).unwrap_err();
    }
}

#[test]
fn news_that_waits_goes_before_what_comes_after_it() {
    let (harness, _forge) = bitbucket_harness("news-order");
    let _ = failed_check_while_origin_is_unread(&harness);
    {
        let mut state = lock(&harness.engine.state);
        state.origin_failures.clear();
        let later = Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 12,
                comments: 1,
                ..Default::default()
            },
            text: "a later comment".into(),
        };
        state.deliver_wake("t", later);
    }
    turn_started(&harness);
    let prompt = prompts(&harness.adapter).remove(0);
    assert!(prompt.find("lint").unwrap() < prompt.find("a later comment").unwrap());
    assert!(!lock(&harness.engine.state).pending_wakes.contains_key("t"));
}

#[test]
fn a_push_never_follows_an_origin_that_moved_after_it_was_asked_for() {
    let repo = git::tests::temp_repository("engine-moved-push");
    let remote = |name: &str| {
        let dir = scratch_dir(name).to_string_lossy().into_owned();
        git_in(&dir, &["init", "--bare"]);
        dir
    };
    let (asked, other) = (remote("moved-push-asked"), remote("moved-push-other"));
    let dir = repo.to_string_lossy().into_owned();
    git_in(&dir, &["remote", "add", "origin", &asked]);
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("moved-push", repo, store, Vec::new());
    git_in(&harness.root, &["switch", "-c", "fix/moved"]);
    std::fs::write(Path::new(&harness.root).join("new.txt"), "new").unwrap();
    let (root, moved_to) = (harness.root.clone(), other.clone());
    lock(&harness.engine.state).notify = Arc::new(move |notification| {
        if let Notification::GitActionProgress(progress) = notification
            && progress.phase == hoshi_core::GitActionPhase::Committing
        {
            git_in(&root, &["remote", "set-url", "origin", &moved_to]);
        }
    });
    let run = |action| {
        let request = GitActionRequest {
            action,
            message: Some("fix: moved".into()),
            paths: None,
            new_branch: false,
            draft: false,
        };
        harness.engine.run_git_action("t", &request)
    };

    let result = run(GitAction::CommitPush);
    assert!(
        matches!(result, Err(CommandError::OriginChanged { .. })),
        "{result:?}"
    );
    for remote in [&asked, &other] {
        assert!(git::branch_tip(remote, "fix/moved").is_none());
    }
    run(GitAction::Push).unwrap();
    assert!(git::branch_tip(&other, "fix/moved").is_some());
}

#[test]
fn a_thread_that_moved_on_while_hoshi_started_does_not_go_on_by_itself() {
    let cut = |name: &str| {
        let dir = scratch_dir(name);
        let database = dir.join("state.sqlite");
        let session = ProviderOutput::SessionStarted {
            session_id: "s1".into(),
        };
        let store = Store::open(&database).unwrap();
        let harness = Harness::new(name, dir, store, vec![session]);
        harness.send("t", "m1", "long task");
        session_started(&harness);
        drop(harness);
        let (engine, adapter, events) = reopen(name, &database);
        assert_eq!(lock(&engine.state).recovery.cut_threads(), ["t"]);
        (engine, adapter, events)
    };

    let (engine, adapter, _events) = cut("cut-then-stopped");
    lock(&engine.state).hold_for_stop("t");
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());

    let (engine, adapter, _events) = cut("cut-then-rewound");
    engine.rewind_thread("t", "m1", false).unwrap();
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());

    let (engine, adapter, events) = cut("cut-then-sent");
    let message = Command::MessageSend {
        thread_id: "t".into(),
        message_id: "m2".into(),
        text: "something else".into(),
        attachments: Vec::new(),
        author: hoshi_core::MessageAuthor::User,
    };
    engine.dispatch(message).unwrap();
    assert_eq!(next_turn_start(&events).as_deref(), Some("m2"));
    finish(&adapter, 0, TurnOutcome::Completed);
    wait_until(|| {
        lock(&engine.state)
            .model
            .thread("t")
            .is_some_and(|thread| thread.active_turn_id.is_none())
    });
    engine.continue_cut_threads();
    assert_eq!(adapter.requests.lock().unwrap().len(), 1);

    let (engine, adapter, events) = cut("cut-then-read");
    lock(&engine.state).origins_read.clear();
    engine.continue_cut_threads();
    next_turn_start(&events).unwrap();
    assert!(lock(&engine.state).origins_read.contains_key("p"));
    assert!(
        adapter.requests.lock().unwrap()[0]
            .prompt
            .contains(recovery::CONTINUE_PROMPT)
    );

    let (engine, adapter, _events) = cut("cut-then-quit");
    engine.close_lingering_agents();
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());
}

#[test]
fn a_message_about_a_pull_request_is_checked_again_once_its_worktree_is_back() {
    let (harness, _forge) = bitbucket_harness("message-to-released");
    let id = "r1234567-rest";
    harness
        .create_thread(id, ThreadWorkspace::NewWorktree)
        .unwrap();
    let url = "https://bitbucket.org/acme/shop/pull-requests/12";
    harness.engine.set_pull_request_link(id, Some(url)).unwrap();
    harness.engine.release_worktree(id).unwrap();
    let hooks = Path::new(&harness.root).join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    let moves = "#!/bin/sh\ngit config remote.origin.url https://bitbucket.org/acme/store.git\n";
    std::fs::write(&hook, moves).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let send = |message_id: &str| {
        let message = Command::MessageSend {
            thread_id: id.into(),
            message_id: message_id.into(),
            text: "address the comments".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Hoshi,
        };
        harness.engine.dispatch_about_pull_request(message, url)
    };

    assert_eq!(send("m1"), Err(CommandError::ForgeUnavailable));
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    let worktree = harness.thread(id).worktree_path.unwrap();
    assert!(Path::new(&worktree).exists());

    std::fs::remove_file(&hook).unwrap();
    move_origin(&harness, "shop");
    send("m2").unwrap();
    assert_eq!(turn_started(&harness), "m2");
}

/// The sync reads that the thread's pull request ended.
fn closes(state: &mut State, ended: PullRequest) {
    let (now, at) = (Instant::now(), Utc::now());
    let forge = ended.forge;
    state
        .pull_requests
        .record("t", forge, Ok(Some(ended)), false, now, at);
}

#[test]
fn an_archived_thread_is_read_until_its_news_is_told() {
    let (harness, _forge) = bitbucket_harness("archived-sync");
    let _ = watched_checks(&harness);
    let merged = PullRequest {
        state: hoshi_core::PullRequestState::Merged,
        ..lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .unwrap()
            .clone()
    };
    let archive = Command::ThreadArchive {
        thread_id: "t".into(),
        archived: true,
    };
    harness.engine.dispatch(archive).unwrap();
    let mut state = lock(&harness.engine.state);
    let due = |state: &mut State| {
        state.pull_requests.check_soon("t");
        let jobs = state.due_pull_request_jobs().len();
        let synced = state.projects_to_sync().contains("p");
        assert_eq!(jobs == 1, synced);
        synced
    };
    assert!(due(&mut state));
    closes(&mut state, merged);
    assert!(due(&mut state));
    state.stop_watching("t");
    assert!(!due(&mut state));
}

#[test]
fn a_branch_stays_with_its_thread_while_the_news_of_its_end_waits() {
    let (harness, _forge) = bitbucket_harness("news-of-gone-branch");
    let _ = failed_check_while_origin_is_unread(&harness);
    let mut state = lock(&harness.engine.state);
    state.commit_branch_read("t", Some("fix/login".into()));
    state.root_branches.insert("p".into(), Some("main".into()));
    let merged = PullRequest {
        state: hoshi_core::PullRequestState::Merged,
        ..state.pull_requests.get("t").unwrap().clone()
    };
    closes(&mut state, merged);

    let ended = |state: &State| state.deleted_root_branch_after_sync("t", "fix/login", false);
    assert!(ended(&state).is_none());
    state.pending_wakes.clear();
    assert!(ended(&state).is_some());
}

#[test]
fn an_agent_changes_nothing_once_origin_moves_while_it_prepares_to() {
    let (harness, forge) = bitbucket_harness("moved-while-preparing");
    *forge.detail.lock().unwrap() = Some(PullRequestDetail {
        checks: vec![hoshi_core::PullRequestCheck {
            name: "lint".into(),
            state: hoshi_core::ChecksState::Failing,
            skipped: false,
            url: None,
        }],
        ..bitbucket_detail()
    });
    let weak = Arc::downgrade(&harness.engine.state);
    for (tool, arguments) in [
        (
            "pull_request_act",
            serde_json::json!({ "number": 12, "action": "merge", "head": "1234567890ab" }),
        ),
        ("pipeline_rerun", serde_json::json!({ "number": 12 })),
    ] {
        let root = harness.root.clone();
        forge.on_next_lookup(move || {
            let store = "https://bitbucket.org/acme/store.git";
            git_in(&root, &["remote", "set-url", "origin", store]);
        });
        let error = bitbucket_tools::call(&weak, "t", tool, &arguments).unwrap_err();
        assert!(error.contains("moved from"), "{error}");
        move_origin(&harness, "shop");
    }
    assert!(forge.acted.lock().unwrap().is_empty());
}

#[test]
fn a_message_about_a_pull_request_origin_left_is_not_sent() {
    let (harness, _forge) = bitbucket_harness("message-of-left-origin");
    let url = "https://bitbucket.org/acme/shop/pull-requests/12";
    harness
        .engine
        .set_pull_request_link("t", Some(url))
        .unwrap();
    let send = |id: &str, url: &str| {
        let message = Command::MessageSend {
            thread_id: "t".into(),
            message_id: id.into(),
            text: "address the comments".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Hoshi,
        };
        harness.engine.dispatch_about_pull_request(message, url)
    };
    let store = "https://bitbucket.org/acme/store.git";
    git_in(&harness.root, &["remote", "set-url", "origin", store]);
    assert_eq!(send("m1", url), Err(CommandError::ForgeUnavailable));
    assert!(harness.adapter.requests.lock().unwrap().is_empty());

    move_origin(&harness, "shop");
    let another = "https://bitbucket.org/acme/shop/pull-requests/13";
    assert_eq!(send("m2", another), Err(CommandError::ForgeUnavailable));
    send("m3", url).unwrap();
    assert_eq!(turn_started(&harness), "m3");
}

#[test]
fn a_turn_the_user_stopped_does_not_go_on_after_a_restart() {
    let dir = scratch_dir("restart-stopped");
    let database = dir.join("state.sqlite");
    let session = ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    };
    let store = Store::open(&database).unwrap();
    let harness = Harness::new("restart-stopped", dir, store, vec![session]);
    harness.send("t", "m1", "long task");
    session_started(&harness);
    assert!(lock(&harness.engine.state).hold_for_stop("t"));
    drop(harness);

    let (engine, adapter, _events) = reopen("restart-stopped", &database);
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());
    assert!(engine.thread_queue("t").can_resume);
}

#[test]
fn undelivered_pull_request_news_is_found_again_after_a_restart_and_stays_stopped() {
    let (harness, _forge) = bitbucket_harness("restarted-news");
    let fail = failed_check_while_origin_is_unread(&harness);
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    forget_unsaved_news(&harness);
    expire_origin_failure(&harness);
    refresh_project_origin(&harness.engine.state, "p", false);

    fail(&harness);
    assert!(lock(&harness.engine.state).pending_wakes.contains_key("t"));
    assert!(harness.adapter.requests.lock().unwrap().is_empty());

    harness.send("t", "m1", "go on");
    assert_eq!(turn_started(&harness), "m1");
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    turn_started(&harness);
    assert!(prompts(&harness.adapter)[1].contains("lint"));
}

#[test]
fn a_git_action_never_publishes_to_an_origin_that_moved_after_it_started() {
    let (harness, forge) = bitbucket_harness("moved-origin-action");
    let remote = scratch_dir("engine-moved-origin-action-remote");
    let remote_dir = remote.to_string_lossy().into_owned();
    git_in(&remote_dir, &["init", "--bare"]);
    let target = remote_dir.replace('\\', "/");
    let ssh = format!("sh -c 'exec git-receive-pack \"{target}\"' _");
    git_in(&harness.root, &["config", "core.sshCommand", &ssh]);
    git_in(&harness.root, &["switch", "-c", "fix/moved"]);
    std::fs::write(Path::new(&harness.root).join("new.txt"), "new").unwrap();
    let root = harness.root.clone();
    lock(&harness.engine.state).notify = Arc::new(move |notification| {
        if let Notification::GitActionProgress(progress) = notification
            && progress.phase == hoshi_core::GitActionPhase::Committing
        {
            let url = "ssh://git@bitbucket.org/acme/store.git";
            git_in(&root, &["remote", "set-url", "origin", url]);
        }
    });

    let result = harness.engine.run_git_action(
        "t",
        &GitActionRequest {
            action: GitAction::CommitPushPullRequest,
            message: Some("fix: moved".into()),
            paths: None,
            new_branch: false,
            draft: false,
        },
    );

    assert!(matches!(result, Err(CommandError::OriginChanged { .. })));
    assert_eq!(lock(&harness.engine.state).repositories["p"].name, "store");
    assert!(git::branch_tip(&remote_dir, "fix/moved").is_none());
    assert!(forge.opened_in.lock().unwrap().is_empty());
}

#[test]
fn stop_holds_pull_request_news_that_waits_for_an_origin_refresh() {
    let harness = Harness::in_memory("stop-pending-wake", Vec::new());
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    {
        let mut state = lock(&harness.engine.state);
        state.pending_origin_wakes.insert("t".into(), 1);
        let wake = Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 12,
                ..Default::default()
            },
            text: "a check failed".into(),
        };
        state.pending_wakes.insert("t".into(), vec![wake]);
    }

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    {
        let mut state = lock(&harness.engine.state);
        state.finish_pending_origin_wake("t");
        state.deliver_pending_wakes("t");
    }
    assert!(adapter.requests.lock().unwrap().is_empty());

    harness.send("t", "m1", "go on");
    assert_eq!(turn_started(&harness), "m1");
    finish(&adapter, 0, TurnOutcome::Completed);
    turn_started(&harness);
    assert!(prompts(&adapter)[1].contains("a check failed"));
}

#[test]
fn a_linked_pull_request_stays_watched_while_origin_is_elsewhere() {
    let (harness, _forge) = bitbucket_harness("watched-link-detour");
    let url = "https://bitbucket.org/acme/shop/pull-requests/12";
    harness
        .engine
        .set_pull_request_link("t", Some(url))
        .unwrap();
    lock(&harness.engine.state).watch_pull_request("t").unwrap();
    let told = lock(&harness.engine.state).watches["t"].clone();
    let due = || {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.check_soon("t");
        state.due_pull_request_jobs().len()
    };

    lock(&harness.engine.state)
        .store
        .save_pull_request_detail(&hoshi_store::CachedPullRequestDetail {
            thread_id: "t".into(),
            number: 12,
            version: "2026-11-09T12:00:00Z".into(),
            detail: bitbucket_detail(),
        })
        .unwrap();

    move_origin(&harness, "store");
    assert!(harness.thread("t").watching_pull_request);
    let saved = lock(&harness.engine.state).store.pull_request_details();
    assert!(saved.unwrap().is_empty());
    assert_eq!(due(), 0);
    {
        let mut state = lock(&harness.engine.state);
        let wake = Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 12,
                ..Default::default()
            },
            text: "a check failed".into(),
        };
        state.pending_wakes.insert("t".into(), vec![wake]);
        state.deliver_pending_wakes("t");
        assert!(state.pending_wakes.contains_key("t"));
    }
    assert!(harness.adapter.requests.lock().unwrap().is_empty());

    move_origin(&harness, "shop");
    turn_started(&harness);
    assert!(!lock(&harness.engine.state).pending_wakes.contains_key("t"));
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    harness.wait_for_turn_end();
    assert!(harness.thread("t").watching_pull_request);
    {
        let state = lock(&harness.engine.state);
        assert_eq!(state.watches["t"].number, told.number);
        assert_eq!(state.watches["t"].repository, told.repository);
        assert_eq!(state.store.pull_request_watches().unwrap().len(), 1);
    }
    assert!(matches!(
        harness.engine.set_pull_request_link("t", None),
        Err(CommandError::PullRequestWatched)
    ));

    move_origin(&harness, "store");
    {
        let failing = rejecting_store(&harness.data_dir.join("rejected.sqlite"));
        let original = std::mem::replace(&mut lock(&harness.engine.state).store, failing);
        assert!(matches!(
            harness.engine.set_pull_request_link("t", None),
            Err(CommandError::Internal { .. })
        ));
        lock(&harness.engine.state).store = original;
    }
    assert!(harness.thread("t").watching_pull_request);
    assert!(harness.engine.has_pull_request_link("t"));
    harness.engine.set_pull_request_link("t", None).unwrap();
    assert!(!harness.thread("t").watching_pull_request);
    assert!(!harness.engine.has_pull_request_link("t"));
}

#[test]
fn re_adding_origin_emits_detail_cleared_for_matching_linked_pr() {
    let repo = git::tests::temp_repository("engine-linked-origin-return");
    let root = dunce::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    git_in(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    let data_dir = scratch_dir("linked-origin-return-data");
    let cleared = Arc::new(Mutex::new(Vec::<String>::new()));
    let notify: Notify = {
        let cleared = cleared.clone();
        Arc::new(move |notification| {
            if let Notification::PullRequestDetailCleared(thread_id) = notification {
                cleared.lock().unwrap().push(thread_id);
            }
        })
    };
    let engine = Engine::from_store(Store::open_in_memory().unwrap(), &data_dir, notify).unwrap();
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Repo".into(),
            workspace_root: root.clone(),
        })
        .unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t".into(),
            project_id: Some("p".into()),
            title: "t".into(),
            provider: hoshi_core::DEFAULT_PROVIDER.into(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: hoshi_core::AccessMode::FullAccess,
            plan_mode: false,
            workspace: ThreadWorkspace::Local,
        })
        .unwrap();
    wait_until(|| lock(&engine.state).repositories.contains_key("p"));
    lock(&engine.state).watcher = None;

    let linked_pr = FakeBitbucket::pull_request(&hoshi_forge::NewPullRequest {
        head: "fix/linked".into(),
        base: "main".into(),
        title: "Linked".into(),
        body: String::new(),
        draft: false,
    });
    {
        let mut state = lock(&engine.state);
        state.pull_request_links.insert("t".into(), 12);
        state.pull_requests.record(
            "t",
            ForgeKind::Bitbucket,
            Ok(Some(linked_pr)),
            false,
            Instant::now(),
            chrono::Utc::now(),
        );
    }
    cleared.lock().unwrap().clear();

    git_in(&root, &["remote", "remove", "origin"]);
    refresh_project_origin(&engine.state, "p", false);
    assert_eq!(cleared.lock().unwrap().len(), 1);

    git_in(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    refresh_project_origin(&engine.state, "p", false);
    assert_eq!(cleared.lock().unwrap().len(), 2);
}

#[test]
fn non_git_project_under_empty_parent_dot_git_caches_negative_origin() {
    let parent = scratch_dir("origin-empty-parent-git");
    std::fs::create_dir_all(parent.join(".git")).unwrap();
    let project = parent.join("app");
    std::fs::create_dir_all(&project).unwrap();

    let harness = Harness::new(
        "origin-empty-parent-git",
        project,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    wait_until(|| lock(&harness.engine.state).origins_read.contains_key("p"));
    let state = lock(&harness.engine.state);
    assert!(!state.repositories.contains_key("p"));
    assert!(state.origins_read["p"].is_fresh(&harness.root));
}

#[test]
fn an_agent_on_bitbucket_pushes_its_branch_and_opens_its_pull_request() {
    let origin = git::tests::temp_repository("engine-pr-origin");
    let origin_dir = origin.to_string_lossy().into_owned();
    git_in(
        &origin_dir,
        &["config", "receive.denyCurrentBranch", "ignore"],
    );
    let repo = git::tests::temp_repository("engine-pr-tool");
    let harness = Harness::new(
        "pr-tool",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    git_in(&harness.root, &["remote", "add", "origin", &origin_dir]);
    git_in(&harness.root, &["fetch", "origin"]);
    git_in(&harness.root, &["switch", "-c", "fix/login"]);
    git_in(
        &harness.root,
        &["commit", "--allow-empty", "-m", "fix: login"],
    );
    let state = Arc::downgrade(&harness.engine.state);
    let open = |arguments: serde_json::Value| {
        pull_request_tool::create_pull_request(&state, "t", &arguments)
    };
    let arguments = serde_json::json!({ "title": "Fix the login", "description": "Done." });

    assert!(
        open(arguments.clone())
            .unwrap_err()
            .contains("isn't on Bitbucket")
    );
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    let push_target = origin_dir.replace('\\', "/");
    git_in(
        &harness.root,
        &[
            "config",
            "core.sshCommand",
            &format!("sh -c 'exec git-receive-pack \"{push_target}\"' _"),
        ],
    );
    git_in(
        &harness.root,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://git@bitbucket.org/acme/shop.git",
        ],
    );
    refresh_project_origin(&harness.engine.state, "p", false);
    assert!(lock(&harness.engine.state).opens_pull_requests("t"));

    lock(&harness.engine.state)
        .pull_request_links
        .insert("t".into(), 99);
    assert!(
        open(arguments.clone())
            .unwrap_err()
            .contains("unlink_pull_request")
    );
    assert!(forge.opened.lock().unwrap().is_empty());
    assert!(git::branch_tip(&origin_dir, "fix/login").is_none());
    lock(&harness.engine.state).pull_request_links.remove("t");
    let opened = open(arguments.clone()).unwrap();
    assert!(opened.get("warning").is_none());

    assert_eq!(opened["number"], 12);
    assert_eq!(opened["state"], "open");
    assert_eq!(opened["base"], "main");
    assert_eq!(opened["pushed"], true);
    assert!(git::branch_tip(&origin_dir, "fix/login").is_some());
    let sent = forge.opened.lock().unwrap()[0].clone();
    assert_eq!(
        (sent.head.as_str(), sent.body.as_str()),
        ("fix/login", "Done.")
    );
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pull_request| pull_request.number),
        Some(12)
    );
    let again = open(arguments).unwrap_err();
    assert!(
        again.contains("already open") && again.contains("pull-requests/12"),
        "{again}"
    );
    let _ = std::fs::remove_dir_all(&origin);
}

#[test]
fn an_agent_on_bitbucket_reads_and_answers_its_pull_request_within_its_permissions() {
    let repo = git::tests::temp_repository("engine-bitbucket-act");
    let harness = Harness::new(
        "bitbucket-act",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    git_in(
        &harness.root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/acme/shop.git",
        ],
    );
    git_in(&harness.root, &["switch", "-c", "fix/login"]);
    let forge = Arc::new(FakeBitbucket::default());
    harness.engine.set_forges(vec![forge.clone()]);
    let state = Arc::downgrade(&harness.engine.state);
    let call = |tool: &str, arguments: serde_json::Value| {
        bitbucket_tools::call(&state, "t", tool, &arguments)
    };
    let read = |arguments: serde_json::Value| call("pull_request_read", arguments);
    assert!(
        read(serde_json::json!({}))
            .unwrap_err()
            .contains("fix/login has no pull request")
    );
    forge
        .opened
        .lock()
        .unwrap()
        .push(hoshi_forge::NewPullRequest {
            head: "fix/login".into(),
            base: "main".into(),
            title: "Fix the login".into(),
            body: String::new(),
            draft: false,
        });
    let thread = |id: &str, resolved: bool| hoshi_core::ReviewThread {
        id: id.into(),
        path: Some("src/login.rs".into()),
        line: Some(4),
        side: hoshi_core::DiffSide::New,
        resolved,
        comments: vec![hoshi_core::ReviewComment {
            id: id.into(),
            author: Some("bo".into()),
            body: "x".repeat(300),
            created_at: "2026-11-09T12:00:00Z".into(),
            url: String::new(),
            source: String::new(),
            mentions: Vec::new(),
        }],
    };
    *forge.detail.lock().unwrap() = Some(PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "12".into(),
        repository: "acme/shop".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: vec![hoshi_core::MergeMethod::Squash],
        can_edit: true,
        body: "Done.".into(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: Vec::new(),
        review_threads: vec![thread("8", true), thread("9", false)],
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    });

    let shown = read(serde_json::json!({})).unwrap();
    assert_eq!(shown["number"], 12);
    assert_eq!(shown["threads"].as_array().unwrap().len(), 1);
    assert_eq!(shown["threads"][0]["id"], "9");
    assert_eq!(
        shown["threads"][0]["comments"][0]["body"]
            .as_str()
            .map(str::len),
        Some(300)
    );
    assert_eq!(shown["resolvedThreads"], 1);

    let act = |arguments: serde_json::Value| call("pull_request_act", arguments);
    act(serde_json::json!({ "action": "resolve", "id": "9" })).unwrap();
    let set_access = |access_mode, plan_mode| {
        harness
            .engine
            .dispatch(Command::ThreadAccessSet {
                thread_id: "t".into(),
                access_mode,
                plan_mode,
            })
            .unwrap();
    };
    set_access(hoshi_core::AccessMode::FullAccess, true);
    assert!(
        act(serde_json::json!({ "action": "comment", "body": "Hi" }))
            .unwrap_err()
            .contains("planning")
    );
    let rerun = || call("pipeline_rerun", serde_json::json!({})).unwrap_err();
    assert!(rerun().contains("planning"));
    set_access(hoshi_core::AccessMode::AcceptEdits, false);
    assert!(rerun().contains("leave that to the user"));
    let merge = serde_json::json!({ "action": "merge", "head": "1234567890abcdef" });
    assert!(
        act(merge.clone())
            .unwrap_err()
            .contains("leave that to the user")
    );
    set_access(hoshi_core::AccessMode::FullAccess, false);
    assert!(
        act(serde_json::json!({ "action": "merge", "head": "7654321" }))
            .unwrap_err()
            .contains("the head is now")
    );
    forge.queues.store(true, Ordering::Relaxed);
    let queued = act(merge.clone()).unwrap();
    assert_eq!(queued["done"], false);
    assert!(queued["pending"].as_str().unwrap().contains("isn't merged"));
    forge.queues.store(false, Ordering::Relaxed);
    forge.acted.lock().unwrap().pop();
    forge.lags.store(true, Ordering::Relaxed);
    let merged = act(merge).unwrap();
    assert_eq!(merged["done"], true);
    assert!(merged.get("pending").is_none());
    assert_eq!(
        *forge.acted.lock().unwrap(),
        [
            PullRequestAction::SetThreadResolved {
                thread_id: "9".into(),
                resolved: true
            },
            PullRequestAction::Merge {
                method: hoshi_core::MergeMethod::Squash
            },
        ]
    );

    forge.acted.lock().unwrap().clear();
    *forge.pushed.lock().unwrap() = Some("feedfacefeed".into());
    let approve = |head: &str| act(serde_json::json!({ "action": "approve", "head": head }));
    let moved = approve("1234567890ab").unwrap_err();
    assert!(moved.contains("feedfacefeed") && moved.contains("taken back"));
    assert_eq!(
        *forge.acted.lock().unwrap(),
        [true, false].map(|approved| PullRequestAction::SetApproved { approved })
    );
    approve("feedfacefeed").unwrap();
    let last = || forge.acted.lock().unwrap().last().cloned();
    let review = |action: &str, reviewer: &str| {
        act(serde_json::json!({ "action": action, "reviewer": reviewer }))
    };
    let added = review("add_reviewer", "Cleo Park").unwrap();
    assert_eq!(added["reviewer"], "Cleo Park (cleo)");
    let asked = PullRequestAction::RequestReviewers {
        ids: vec!["{7}".into()],
    };
    assert_eq!(last(), Some(asked));
    let removed = |id: &str| PullRequestAction::RemoveReviewers {
        names: vec![id.into()],
    };
    review("remove_reviewer", "Dee Park").unwrap();
    assert_eq!(last(), Some(removed("{3}")));
    review("remove_reviewer", "@bo").unwrap();
    assert_eq!(
        last(),
        Some(removed("{5}")),
        "the other bo isn't a reviewer"
    );
    review("remove_reviewer", "Gus Old").unwrap();
    assert_eq!(last(), Some(removed("{6}")), "they left the workspace");
    let done = forge.acted.lock().unwrap().len();
    for (action, unclear, why) in [
        ("remove_reviewer", "Ana Lee", "among its reviewers"),
        ("add_reviewer", "bo", "2 people"),
        ("add_reviewer", "zoe", "in the workspace"),
        ("add_reviewer", "Ana Lee", "author"),
    ] {
        let refused = review(action, unclear).unwrap_err();
        assert!(refused.contains(why), "{unclear}: {refused}");
    }
    assert_eq!(forge.acted.lock().unwrap().len(), done);
    *forge.pushed.lock().unwrap() = Some("0123456789ab".into());
    let merged = act(serde_json::json!({ "action": "merge", "head": "feedfacefeed" })).unwrap();
    let warning = merged["warning"].as_str().unwrap();
    assert!(warning.contains("0123456789ab") && warning.contains("was merged"));

    let unverified = |approved: serde_json::Value| {
        let warning = approved["warning"].as_str().unwrap();
        assert!(warning.contains("couldn't be read"), "{warning}");
    };
    forge.closed_after.store(true, Ordering::Relaxed);
    forge.acted.lock().unwrap().clear();
    let closed = act(serde_json::json!({ "action": "merge", "head": "0123456789ab" })).unwrap();
    assert_eq!(closed["done"], false);
    assert!(closed.get("closed").is_some() && closed.get("pending").is_none());
    forge.acted.lock().unwrap().clear();
    unverified(approve("0123456789ab").unwrap());
    forge.closed_after.store(false, Ordering::Relaxed);

    forge.unreadable_after.store(true, Ordering::Relaxed);
    forge.acted.lock().unwrap().clear();
    let merged = act(serde_json::json!({ "action": "merge", "head": "0123456789ab" })).unwrap();
    assert!(merged.get("unconfirmed").is_some());
    assert!(merged.get("done").is_none() && merged.get("pending").is_none());
    forge.acted.lock().unwrap().clear();
    unverified(approve("0123456789ab").unwrap());
}

#[test]
fn a_worktree_thread_runs_in_its_own_worktree_until_deleted() {
    let repo = git::tests::temp_repository("engine-worktree");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("worktree", repo, store, completed_turn());

    harness
        .create_thread("w1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let thread = harness.thread("w1234567-rest");
    let worktree = thread.worktree_path.clone().unwrap();
    harness.send("w1234567-rest", "m1", "work");
    harness.wait_for_turn_end();

    assert_eq!(thread.branch.as_deref(), Some("hoshi/w1234567"));
    assert_eq!(
        git::current_branch(&worktree).as_deref(),
        Some("hoshi/w1234567")
    );
    assert_eq!(harness.adapter.requests.lock().unwrap()[0].cwd, worktree);
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "w1234567-rest".into(),
        })
        .unwrap();
    wait_until(|| !Path::new(&worktree).exists());
}

#[test]
fn a_thread_can_start_on_a_branch_only_origin_has() {
    let origin = git::tests::temp_repository("engine-origin");
    let origin_str = origin.to_string_lossy().into_owned();
    git_in(&origin_str, &["switch", "-c", "feature"]);
    git_in(
        &origin_str,
        &["commit", "--allow-empty", "-m", "feature work"],
    );
    let tip = git_in(&origin_str, &["rev-parse", "HEAD"]);
    git_in(&origin_str, &["switch", "main"]);
    let repo = git::tests::temp_repository("engine-from-branch");
    let harness = Harness::new(
        "from-branch",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    git_in(&harness.root, &["remote", "add", "origin", &origin_str]);
    git_in(&harness.root, &["branch", "mine"]);

    harness
        .create_thread(
            "f1234567-rest",
            ThreadWorkspace::BranchWorktree {
                branch: "feature".into(),
            },
        )
        .unwrap();
    harness
        .create_thread(
            "g1234567-rest",
            ThreadWorkspace::BranchWorktree {
                branch: "mine".into(),
            },
        )
        .unwrap();

    let feature = harness.thread("f1234567-rest");
    let worktree = feature.worktree_path.unwrap();
    assert_eq!(feature.branch.as_deref(), Some("feature"));
    assert_eq!(git_in(&worktree, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git_in(&worktree, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/feature"
    );
    let mine = harness.thread("g1234567-rest");
    assert_eq!(
        git::current_branch(&mine.worktree_path.unwrap()).as_deref(),
        Some("mine")
    );
    assert!(matches!(
        harness.create_thread(
            "h1234567-rest",
            ThreadWorkspace::BranchWorktree {
                branch: "nowhere".into(),
            },
        ),
        Err(CommandError::WorktreeFailed { .. })
    ));
}

fn git_in(dir: &str, args: &[&str]) -> String {
    git::stdout(dir, args).unwrap().trim().to_owned()
}

/// The thread's pull request, as the sync would have read it.
fn set_pull_request(
    harness: &Harness,
    thread_id: &str,
    state: hoshi_core::PullRequestState,
    head_sha: Option<String>,
) {
    let branch = harness.thread(thread_id).branch.unwrap();
    let pull_request = hoshi_core::PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Work".into(),
        url: "https://github.com/o/r/pull/7".into(),
        author: None,
        head_branch: branch,
        head_sha,
        base_branch: "main".into(),
        state,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-07T12:00:00Z".into(),
    };
    lock(&harness.engine.state).pull_requests.record(
        thread_id,
        ForgeKind::Github,
        Ok(Some(pull_request)),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );
}

fn commit_in(dir: &str, file: &str) -> String {
    std::fs::write(Path::new(dir).join(file), "work").unwrap();
    git_in(dir, &["add", file]);
    git_in(dir, &["commit", "-m", file]);
    git_in(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_released_worktree_comes_back_with_the_next_message() {
    let repo = git::tests::temp_repository("engine-release");
    let harness = Harness::new(
        "release",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness
        .create_thread("r1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("r1234567-rest").worktree_path.unwrap();

    harness.engine.release_worktree("r1234567-rest").unwrap();

    let thread = harness.thread("r1234567-rest");
    assert!(!Path::new(&worktree).exists());
    assert!(thread.worktree_released);
    assert_eq!(thread.branch.as_deref(), Some("hoshi/r1234567"));
    assert!(git::branch_tip(&harness.root, "hoshi/r1234567").is_some());

    harness.send("r1234567-rest", "m1", "go on");
    harness.wait_for_turn_end();

    assert!(Path::new(&worktree).is_dir());
    assert!(!harness.thread("r1234567-rest").worktree_released);
    assert_eq!(harness.adapter.requests.lock().unwrap()[0].cwd, worktree);
}

#[test]
fn a_worktree_with_uncommitted_files_is_kept() {
    let repo = git::tests::temp_repository("engine-dirty");
    let harness = Harness::new("dirty", repo, Store::open_in_memory().unwrap(), Vec::new());
    harness
        .create_thread("d1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("d1234567-rest").worktree_path.unwrap();
    std::fs::write(Path::new(&worktree).join("notes.txt"), "draft").unwrap();

    let refused = harness.engine.release_worktree("d1234567-rest");

    assert_eq!(
        refused,
        Err(CommandError::WorktreeDirty {
            thread_id: "d1234567-rest".into()
        })
    );
    assert!(Path::new(&worktree).join("notes.txt").exists());
    assert!(!harness.thread("d1234567-rest").worktree_released);
}

#[test]
fn a_lock_left_by_a_finished_agent_is_lifted_and_a_live_one_kept() {
    let repo = git::tests::temp_repository("engine-locked");
    let harness = Harness::new("locked", repo, Store::open_in_memory().unwrap(), Vec::new());
    for id in ["l1234567-rest", "k1234567-rest"] {
        harness
            .create_thread(id, ThreadWorkspace::NewWorktree)
            .unwrap();
    }
    let stale = harness.thread("l1234567-rest").worktree_path.unwrap();
    let kept = harness.thread("k1234567-rest").worktree_path.unwrap();
    // No process has this pid: the agent is gone.
    let gone = "claude session work (pid 4294967294)";
    git_in(
        &harness.root,
        &["worktree", "lock", "--reason", gone, &stale],
    );
    git_in(
        &harness.root,
        &["worktree", "lock", "--reason", "mine", &kept],
    );

    harness.engine.release_worktree("l1234567-rest").unwrap();
    let refused = harness.engine.release_worktree("k1234567-rest");

    assert!(!Path::new(&stale).exists());
    assert_eq!(
        refused,
        Err(CommandError::WorktreeLocked {
            thread_id: "k1234567-rest".into(),
            reason: "mine".into()
        })
    );
    assert!(Path::new(&kept).is_dir());
}

#[test]
fn cleaning_up_waits_for_a_merge_and_keeps_local_only_commits() {
    let repo = git::tests::temp_repository("engine-cleanup-refused");
    let harness = Harness::new(
        "cleanup-refused",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("c1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("c1234567-rest").worktree_path.unwrap();
    let pushed = commit_in(&worktree, "a.txt");
    set_pull_request(
        &harness,
        "c1234567-rest",
        hoshi_core::PullRequestState::Open,
        Some(pushed.clone()),
    );
    assert_eq!(
        harness.engine.clean_up_thread("c1234567-rest"),
        Err(CommandError::PullRequestNotMerged {
            thread_id: "c1234567-rest".into()
        })
    );

    commit_in(&worktree, "after-merge.txt");
    set_pull_request(
        &harness,
        "c1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(pushed),
    );

    assert_eq!(
        harness.engine.clean_up_thread("c1234567-rest"),
        Err(CommandError::UnpushedCommits {
            thread_id: "c1234567-rest".into()
        })
    );
    assert!(Path::new(&worktree).is_dir());
    assert!(git::branch_tip(&harness.root, "hoshi/c1234567").is_some());
}

#[test]
fn a_linked_merge_does_not_authorize_manual_or_automatic_cleanup() {
    let repo = git::tests::temp_repository("linked-merge");
    let harness = Harness::new(
        "linked-merge",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let id = "f1234567-rest";
    harness
        .create_thread(id, ThreadWorkspace::NewWorktree)
        .unwrap();
    let path = harness.thread(id).worktree_path.unwrap();
    let head = commit_in(&path, "feature.txt");
    set_pull_request(
        &harness,
        id,
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );
    lock(&harness.engine.state)
        .pull_request_links
        .insert(id.into(), 7);
    assert!(matches!(
        harness.engine.clean_up_thread(id),
        Err(CommandError::PullRequestNotMerged { .. })
    ));
    assert!(harness.engine.delete_merged_worktrees().removed.is_empty());
    assert!(Path::new(&path).is_dir());
}

#[test]
fn neither_manual_cleanup_nor_a_sweep_can_release_a_successor_checkout() {
    let repo = git::tests::temp_repository("sweep-changed");
    let harness = Harness::new(
        "sweep-changed",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let id = "g1234567-rest";
    harness
        .create_thread(id, ThreadWorkspace::NewWorktree)
        .unwrap();
    let path = harness.thread(id).worktree_path.unwrap();
    let head = commit_in(&path, "feature.txt");
    set_pull_request(
        &harness,
        id,
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );
    let engine = &harness.engine;
    let candidate = merged_worktrees::Candidate::for_thread(&lock(&engine.state), id).unwrap();
    assert!(candidate.matches_checkout());
    git::stdout(&path, &["switch", "-c", "successor"]).unwrap();
    assert!(!candidate.matches_checkout());
    let refused = || {
        assert!(matches!(
            engine.clean_up_thread(id),
            Err(CommandError::PullRequestNotMerged { .. })
        ));
        assert!(!harness.thread(id).archived);
        assert_eq!(git::current_branch(&path).as_deref(), Some("successor"));
    };
    refused();
    lock(&engine.state).commit_branch_read(id, Some("successor".into()));
    refused();
    assert!(matches!(
        release_worktree(&engine.state, &engine.terminals, id, Some(&candidate)),
        Err(CommandError::PullRequestNotMerged { .. })
    ));
    assert!(Path::new(&path).is_dir());
}

#[test]
fn the_sweep_removes_merged_worktrees_and_keeps_their_branches() {
    let repo = git::tests::temp_repository("engine-merged-sweep");
    let harness = Harness::new(
        "merged-sweep",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    for id in [
        "s1234567-rest",
        "o1234567-rest",
        "p1234567-rest",
        "d1234567-rest",
    ] {
        harness
            .create_thread(id, ThreadWorkspace::NewWorktree)
            .unwrap();
    }
    let path = |id: &str| harness.thread(id).worktree_path.unwrap();
    let (merged, open, moved_on) = (
        path("s1234567-rest"),
        path("o1234567-rest"),
        path("p1234567-rest"),
    );
    let head = commit_in(&merged, "a.txt");
    set_pull_request(
        &harness,
        "s1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head[..12].to_owned()),
    );
    let head = commit_in(&open, "b.txt");
    set_pull_request(
        &harness,
        "o1234567-rest",
        hoshi_core::PullRequestState::Open,
        Some(head),
    );
    let head = commit_in(&moved_on, "c.txt");
    commit_in(&moved_on, "after-merge.txt");
    set_pull_request(
        &harness,
        "p1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );
    let dirty = path("d1234567-rest");
    let head = commit_in(&dirty, "d.txt");
    std::fs::write(Path::new(&dirty).join("draft.txt"), "wip").unwrap();
    set_pull_request(
        &harness,
        "d1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );

    let mut cleanup = harness.engine.delete_merged_worktrees();
    assert_eq!(cleanup.removed, ["s1234567-rest"]);
    assert_eq!(harness.engine.merged_cleanup(), Some(cleanup.clone()));
    cleanup.kept.sort();
    assert_eq!(
        cleanup.kept,
        [
            ("d1234567-rest".to_owned(), KeptReason::Changes),
            ("p1234567-rest".to_owned(), KeptReason::NewCommits),
        ]
    );
    assert!(Path::new(&dirty).is_dir());

    assert!(!Path::new(&merged).exists());
    assert!(harness.thread("s1234567-rest").worktree_released);
    assert!(git::branch_tip(&harness.root, "hoshi/s1234567").is_some());
    assert!(Path::new(&open).is_dir());
    assert!(
        Path::new(&moved_on).is_dir(),
        "commits after the merge stay checked out"
    );
}

#[test]
fn releasing_a_worktree_waits_for_concurrent_branch_reads() {
    let repo = git::tests::temp_repository("engine-release-branch-race");
    let harness = Harness::new(
        "release-branch-race",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let ids: Vec<String> = (0..6).map(|i| format!("w{i}123456-rest")).collect();
    for id in &ids {
        harness
            .create_thread(id, ThreadWorkspace::NewWorktree)
            .unwrap();
    }
    let worktrees: Vec<String> = ids
        .iter()
        .map(|id| harness.thread(id).worktree_path.unwrap())
        .collect();
    let weak = Arc::downgrade(&harness.engine.state);
    let stop = Arc::new(AtomicBool::new(false));
    let reader_ids = ids.clone();
    let reader_stop = stop.clone();
    let (started, ready) = std::sync::mpsc::sync_channel(0);
    let reader = thread::spawn(move || {
        started.send(()).unwrap();
        while !reader_stop.load(Ordering::Relaxed) {
            read_branches(&weak, &reader_ids);
        }
    });
    ready.recv().unwrap();

    for id in &ids {
        harness.engine.release_worktree(id).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();

    for (id, worktree) in ids.iter().zip(&worktrees) {
        assert!(!Path::new(worktree).exists());
        assert!(harness.thread(id).worktree_released);
    }
}

#[test]
fn a_failed_branch_read_does_not_clear_the_thread_branch() {
    let repo = git::tests::temp_repository("engine-failed-branch-read");
    let config_path = repo.join(".git").join("config");
    let harness = Harness::new(
        "failed-branch-read",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("s1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("s1234567-rest").worktree_path.unwrap();
    let weak = Arc::downgrade(&harness.engine.state);

    let original_config = std::fs::read(&config_path).unwrap();
    read_root_branches(&weak, &["p".into()]);
    assert_eq!(
        harness.engine.snapshot().project_branches,
        vec![hoshi_core::ProjectBranch {
            project_id: "p".into(),
            branch: Some("main".into()),
        }]
    );
    std::fs::write(&config_path, "[broken\n").unwrap();
    read_branches(&weak, &["s1234567-rest".into()]);
    read_root_branches(&weak, &["p".into()]);
    std::fs::write(&config_path, &original_config).unwrap();

    assert_eq!(
        harness.thread("s1234567-rest").branch.as_deref(),
        Some("hoshi/s1234567")
    );
    assert_eq!(
        harness.engine.snapshot().project_branches,
        vec![hoshi_core::ProjectBranch {
            project_id: "p".into(),
            branch: Some("main".into()),
        }]
    );

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let deadline = Instant::now() + Duration::from_secs(5);
        let _lock = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&config_path)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(32) && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("failed to lock {}: {error}", config_path.display()),
            }
        };
        read_branches(&weak, &["s1234567-rest".into()]);
        drop(_lock);
        assert_eq!(
            harness.thread("s1234567-rest").branch.as_deref(),
            Some("hoshi/s1234567")
        );
    }

    git::stdout(&worktree, &["checkout", "--detach", "HEAD"]).unwrap();
    read_branches(&weak, &["s1234567-rest".into()]);
    assert_eq!(harness.thread("s1234567-rest").branch, None);
}

#[test]
fn a_failed_branch_read_still_completes_worktree_adoption_and_session_moves() {
    let repo = git::tests::temp_repository("engine-move-branch-read-error");
    let config_path = repo.join(".git").join("config");
    let discovered = repo.with_extension("discovered");
    let _ = std::fs::remove_dir_all(&discovered);
    let harness = Harness::new(
        "move-branch-read-error",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let before = git::worktrees(&harness.root).unwrap();
    git::add_worktree(&harness.root, &discovered, "feat/discovered").unwrap();
    let discovered_str = git::normalize(&discovered.to_string_lossy());
    let dot_git = discovered.join(".git");
    let original_dot_git = std::fs::read(&dot_git).unwrap();
    std::fs::write(&dot_git, "gitdir: nonexistent\n").unwrap();

    let mut workspace = worktree::TurnWorkspace {
        repository: harness.root.clone(),
        worktrees_before: before,
        tool_inputs: Vec::new(),
        moved: false,
    };
    workspace.record_tool_input(&format!("cd {discovered_str} && ls"));
    let check = WorktreeCheck {
        turn_id: "turn-1".into(),
        workspace,
        claimed: Vec::new(),
        cwd_before: Some(git::normalize(&harness.root)),
    };
    let weak = Arc::downgrade(&harness.engine.state);
    attach_created_worktree(&weak, "t", &check);

    let thread = harness.thread("t");
    assert_eq!(
        thread.worktree_path.as_deref(),
        Some(discovered_str.as_str())
    );
    assert!(thread.worktree_adopted);

    std::fs::write(&dot_git, &original_dot_git).unwrap();
    read_branches(&weak, &["t".into()]);
    assert_eq!(
        harness.thread("t").branch.as_deref(),
        Some("feat/discovered")
    );

    let original_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "[broken\n").unwrap();
    {
        let mut state = lock(&harness.engine.state);
        state
            .session_moves
            .insert("t".into(), git::normalize(&harness.root));
    }
    follow_session_move(
        weak.clone(),
        "t".into(),
        git::normalize(&harness.root),
        check,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.thread("t").worktree_path.is_some() {
        assert!(
            Instant::now() < deadline,
            "session move back to root was abandoned on branch read failure"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        harness.thread("t").branch.as_deref(),
        Some("feat/discovered")
    );

    std::fs::write(&config_path, &original_config).unwrap();
    read_branches(&weak, &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
    let _ = git::remove_worktree(&harness.root, &discovered_str);
}

#[test]
fn cleaning_up_a_merged_thread_removes_only_local_things() {
    let repo = git::tests::temp_repository("engine-cleanup");
    let harness = Harness::new(
        "cleanup",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("m1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("m1234567-rest").worktree_path.unwrap();
    let head = commit_in(&worktree, "a.txt");
    set_pull_request(
        &harness,
        "m1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );

    harness.engine.clean_up_thread("m1234567-rest").unwrap();

    let thread = harness.thread("m1234567-rest");
    assert!(!Path::new(&worktree).exists());
    assert!(git::branch_tip(&harness.root, "hoshi/m1234567").is_none());
    assert!(thread.archived);
    assert_eq!(thread.worktree_path, None);
    assert_eq!(thread.branch, None);
    assert_eq!(thread.session_id, None);
    assert!(git::branch_tip(&harness.root, "main").is_some());
}

#[test]
fn cleaning_up_a_root_thread_goes_back_to_the_base_branch() {
    let repo = git::tests::temp_repository("engine-cleanup-root");
    let harness = Harness::new(
        "cleanup-root",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("r1234567-rest", ThreadWorkspace::Local)
        .unwrap();
    git_in(&harness.root, &["branch", "feature"]);
    harness
        .engine
        .switch_branch("r1234567-rest", "feature")
        .unwrap();
    let head = commit_in(&harness.root, "a.txt");
    set_pull_request(
        &harness,
        "r1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );
    std::fs::write(Path::new(&harness.root).join("draft.txt"), "draft").unwrap();

    assert_eq!(
        harness.engine.clean_up_thread("r1234567-rest"),
        Err(CommandError::WorktreeDirty {
            thread_id: "r1234567-rest".into()
        })
    );
    assert_eq!(
        git::current_branch(&harness.root).as_deref(),
        Some("feature")
    );

    std::fs::remove_file(Path::new(&harness.root).join("draft.txt")).unwrap();
    harness.engine.clean_up_thread("r1234567-rest").unwrap();

    let thread = harness.thread("r1234567-rest");
    assert_eq!(git::current_branch(&harness.root).as_deref(), Some("main"));
    assert!(git::branch_tip(&harness.root, "feature").is_none());
    assert!(thread.archived);
    assert_eq!(thread.session_id, None);
}

#[test]
fn a_root_cleanup_that_fails_after_switching_still_tells_the_threads_sharing_the_root() {
    let repo = git::tests::temp_repository("engine-cleanup-root-fails");
    let harness = Harness::new(
        "cleanup-root-fails",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("r1234567-rest", ThreadWorkspace::Local)
        .unwrap();
    harness
        .create_thread("s1234567-rest", ThreadWorkspace::Local)
        .unwrap();
    git_in(&harness.root, &["branch", "feature"]);
    harness
        .engine
        .switch_branch("r1234567-rest", "feature")
        .unwrap();
    let head = commit_in(&harness.root, "a.txt");
    set_pull_request(
        &harness,
        "r1234567-rest",
        hoshi_core::PullRequestState::Merged,
        Some(head),
    );
    let root = harness.root.clone();
    lock(&harness.engine.state).record_switched_branch(
        "s1234567-rest",
        &root,
        Some("feature".into()),
    );
    assert_eq!(
        harness.thread("s1234567-rest").branch.as_deref(),
        Some("feature")
    );
    let lock_file = Path::new(&harness.root).join(".git/refs/heads/feature.lock");
    std::fs::write(&lock_file, "").unwrap();

    assert!(matches!(
        harness.engine.clean_up_thread("r1234567-rest"),
        Err(CommandError::GitFailed { .. })
    ));

    assert_eq!(git::current_branch(&harness.root).as_deref(), Some("main"));
    assert_eq!(
        harness.thread("s1234567-rest").branch.as_deref(),
        Some("main")
    );
    std::fs::remove_file(lock_file).unwrap();
}

fn bash(command: &str) -> ProviderOutput {
    ProviderOutput::ToolCallStarted {
        item_id: command.into(),
        name: "Bash".into(),
        input: serde_json::json!({ "command": command }).to_string(),
    }
}

fn interrupt(harness: &Harness) {
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
}

fn turn_changes(harness: &Harness) -> Vec<DiffFile> {
    harness.wait_for(|event| match event {
        Event::ItemAdded { item } => match item.content {
            ItemContent::TurnChanges { files: Some(files) } => Some(files),
            _ => None,
        },
        _ => None,
    })
}

fn paths_of(files: &[DiffFile]) -> Vec<&str> {
    files.iter().map(|file| file.path.as_str()).collect()
}

/// A folder beside the project's, named after it as agents name the worktrees they add.
fn sibling(repo: &Path, suffix: &str) -> PathBuf {
    let name = repo.file_name().unwrap().to_string_lossy();
    let path = repo.with_file_name(format!("{name}-{suffix}"));
    let _ = std::fs::remove_dir_all(&path);
    path
}

#[test]
fn a_worktree_the_agent_adds_beside_the_project_and_works_in_becomes_the_thread_folder() {
    let repo = git::tests::temp_repository("engine-agent-worktree");
    commit_in(&repo.to_string_lossy(), "README.md");
    let worktree = sibling(&repo, "1234");
    let name = worktree.file_name().unwrap().to_string_lossy().into_owned();
    let script = vec![
        bash(&format!("git worktree add ../{name} -b fix/1234 main")),
        bash(&format!("cd ../{name} && echo fixed > fix.txt")),
    ];
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("agent-worktree", repo.clone(), store, script);
    std::fs::write(repo.join("draft.txt"), "mine\n").unwrap();
    harness.send("t", "m1", "add a worktree for ticket 1234 and fix it there");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));

    git::add_worktree(&harness.root, &worktree, "fix/1234").unwrap();
    std::fs::write(worktree.join("fix.txt"), "fixed\n").unwrap();
    std::fs::write(repo.join("draft.txt"), "mine, edited by hand\n").unwrap();
    interrupt(&harness);

    let expected = git::normalize(&worktree.to_string_lossy());
    let attached = harness.wait_for(|event| match event {
        Event::ThreadWorktreeAttached {
            worktree_path,
            branch,
            ..
        } => Some((worktree_path, branch)),
        _ => None,
    });
    assert_eq!(attached, (expected.clone(), Some("fix/1234".into())));
    let files = turn_changes(&harness);
    assert_eq!(paths_of(&files), ["fix.txt"]);
    assert_eq!(
        harness.engine.turn_diff_files("t", "m1").unwrap().files,
        files
    );
    assert!(harness.thread("t").worktree_adopted);

    harness.engine.rewind_thread("t", "m1", true).unwrap();
    assert!(!worktree.join("fix.txt").exists());
    assert!(repo.join("draft.txt").exists());

    harness.send("t", "m2", "continue");
    assert_eq!(harness.adapter.requests.lock().unwrap()[1].cwd, expected);
    interrupt(&harness);
    harness.wait_for_turn_end();
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(worktree.is_dir());
    let _ = git::remove_worktree(&harness.root, &expected);
}

#[test]
fn an_initializing_worktree_is_not_attached_until_ready() {
    let repo = git::tests::temp_repository("engine-init-worktree");
    let worktree = sibling(&repo, "init");
    let locked_wt = sibling(&repo, "locked");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("init-worktree", repo.clone(), store, Vec::new());
    let before = git::worktrees(&harness.root).unwrap();
    git::add_worktree(&harness.root, &worktree, "feat/init").unwrap();
    let worktree_str = git::normalize(&worktree.to_string_lossy());

    let meta_name = worktree.file_name().unwrap().to_string_lossy().into_owned();
    let admin_dir = repo.join(".git").join("worktrees").join(meta_name);
    let lock_file = admin_dir.join("locked");
    let dot_git = worktree.join(".git");
    let original_dot_git = std::fs::read(&dot_git).unwrap();
    std::fs::write(&lock_file, "inicializando\n").unwrap();
    std::fs::remove_file(&dot_git).unwrap();

    let mut workspace = worktree::TurnWorkspace {
        repository: harness.root.clone(),
        worktrees_before: before.clone(),
        tool_inputs: Vec::new(),
        moved: false,
    };
    workspace.record_tool_input(&format!("cd {worktree_str} && ls"));
    let check = WorktreeCheck {
        turn_id: "turn-1".into(),
        workspace,
        claimed: Vec::new(),
        cwd_before: Some(git::normalize(&harness.root)),
    };
    let weak = Arc::downgrade(&harness.engine.state);
    attach_created_worktree(&weak, "t", &check);
    assert_eq!(harness.thread("t").worktree_path, None);

    std::fs::write(&dot_git, &original_dot_git).unwrap();
    let index_lock = admin_dir.join("index.lock");
    std::fs::write(&index_lock, "").unwrap();
    attach_created_worktree(&weak, "t", &check);
    assert_eq!(harness.thread("t").worktree_path, None);

    std::fs::remove_file(&index_lock).unwrap();
    std::fs::remove_file(&lock_file).unwrap();
    attach_created_worktree(&weak, "t", &check);
    let thread = harness.thread("t");
    assert_eq!(thread.worktree_path.as_deref(), Some(worktree_str.as_str()));
    assert_eq!(thread.branch.as_deref(), Some("feat/init"));

    let _ = git::stdout(
        &harness.root,
        &[
            "worktree",
            "add",
            "--lock",
            "--reason",
            "review",
            "-b",
            "feat/locked",
            &locked_wt.to_string_lossy(),
            "HEAD",
        ],
    )
    .unwrap();
    let locked_str = git::normalize(&locked_wt.to_string_lossy());
    let locked_admin = repo
        .join(".git")
        .join("worktrees")
        .join(locked_wt.file_name().unwrap());
    let locked_index_lock = locked_admin.join("index.lock");
    std::fs::write(&locked_index_lock, "").unwrap();

    let mut locked_workspace = worktree::TurnWorkspace {
        repository: harness.root.clone(),
        worktrees_before: before,
        tool_inputs: Vec::new(),
        moved: false,
    };
    locked_workspace.record_tool_input(&format!("cd {locked_str} && ls"));
    let locked_check = WorktreeCheck {
        turn_id: "turn-2".into(),
        workspace: locked_workspace,
        claimed: Vec::new(),
        cwd_before: Some(worktree_str.clone()),
    };
    attach_created_worktree(&weak, "t", &locked_check);
    assert_eq!(
        harness.thread("t").worktree_path.as_deref(),
        Some(worktree_str.as_str())
    );

    std::fs::remove_file(&locked_index_lock).unwrap();
    attach_created_worktree(&weak, "t", &locked_check);
    let thread = harness.thread("t");
    assert_eq!(thread.worktree_path.as_deref(), Some(locked_str.as_str()));
    assert_eq!(thread.branch.as_deref(), Some("feat/locked"));

    let _ = git::unlock_worktree(&harness.root, &locked_str);
    let _ = git::remove_worktree(&harness.root, &locked_str);
    let _ = git::remove_worktree(&harness.root, &worktree_str);
}

#[test]
fn an_initializing_sibling_preserves_ambiguity_and_stale_discovery_cannot_overwrite_a_move() {
    let repo = git::tests::temp_repository("engine-ambiguous-init");
    let wt_a = sibling(&repo, "alpha");
    let wt_b = sibling(&repo, "beta");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("ambiguous-init", repo.clone(), store, Vec::new());
    let before = git::worktrees(&harness.root).unwrap();
    git::add_worktree(&harness.root, &wt_a, "feat/alpha").unwrap();
    git::add_worktree(&harness.root, &wt_b, "feat/beta").unwrap();
    let a_str = git::normalize(&wt_a.to_string_lossy());
    let b_str = git::normalize(&wt_b.to_string_lossy());

    let b_admin = repo
        .join(".git")
        .join("worktrees")
        .join(wt_b.file_name().unwrap());
    let b_lock = b_admin.join("locked");
    std::fs::write(&b_lock, "initializing\n").unwrap();

    let mut ambiguous = worktree::TurnWorkspace {
        repository: harness.root.clone(),
        worktrees_before: before.clone(),
        tool_inputs: Vec::new(),
        moved: false,
    };
    ambiguous.record_tool_input(&format!("diff -r {a_str} {b_str}"));
    let ambiguous_check = WorktreeCheck {
        turn_id: "turn-1".into(),
        workspace: ambiguous,
        claimed: Vec::new(),
        cwd_before: Some(git::normalize(&harness.root)),
    };
    let weak = Arc::downgrade(&harness.engine.state);
    attach_created_worktree(&weak, "t", &ambiguous_check);
    assert_eq!(harness.thread("t").worktree_path, None);
    std::fs::remove_file(&b_lock).unwrap();

    let mut stale_workspace = worktree::TurnWorkspace {
        repository: harness.root.clone(),
        worktrees_before: before,
        tool_inputs: Vec::new(),
        moved: false,
    };
    stale_workspace.record_tool_input(&format!("cd {a_str} && ls"));
    let stale_check = WorktreeCheck {
        turn_id: "turn-1".into(),
        workspace: stale_workspace,
        claimed: Vec::new(),
        cwd_before: Some(git::normalize(&harness.root)),
    };
    {
        let mut state = lock(&harness.engine.state);
        let events = record_worktree(
            &state.model,
            "t",
            b_str.clone(),
            Some("feat/beta".into()),
            true,
        );
        state.commit(&events, &now()).unwrap();
    }
    attach_created_worktree(&weak, "t", &stale_check);
    assert_eq!(
        harness.thread("t").worktree_path.as_deref(),
        Some(b_str.as_str())
    );

    let _ = git::remove_worktree(&harness.root, &a_str);
    let _ = git::remove_worktree(&harness.root, &b_str);
}

#[test]
fn turn_completion_waits_for_initializing_worktree_before_starting_queued_turn() {
    let repo = git::tests::temp_repository("engine-deferred-queue");
    commit_in(&repo.to_string_lossy(), "README.md");
    let worktree = sibling(&repo, "deferred");
    let name = worktree.file_name().unwrap().to_string_lossy().into_owned();
    let script = vec![
        bash(&format!("git worktree add ../{name} -b feat/deferred main")),
        bash(&format!("cd ../{name} && echo ok > done.txt")),
    ];
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("deferred-queue", repo.clone(), store, script);
    harness.send("t", "m1", "create worktree");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));

    git::add_worktree(&harness.root, &worktree, "feat/deferred").unwrap();
    std::fs::write(worktree.join("done.txt"), "ok\n").unwrap();
    let worktree_str = git::normalize(&worktree.to_string_lossy());
    let admin_dir = repo
        .join(".git")
        .join("worktrees")
        .join(worktree.file_name().unwrap());
    let lock_file = admin_dir.join("locked");
    let dot_git = worktree.join(".git");
    let original_dot_git = std::fs::read(&dot_git).unwrap();
    std::fs::write(&lock_file, "initializing\n").unwrap();
    std::fs::remove_file(&dot_git).unwrap();

    {
        let mut state = lock(&harness.engine.state);
        state.own_turns.insert("m2".into());
    }
    harness.send("t", "m2", "follow up in new worktree");

    let dot_git_restore = dot_git.clone();
    let lock_file_remove = lock_file.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        std::fs::write(&dot_git_restore, &original_dot_git).unwrap();
        let _ = std::fs::remove_file(&lock_file_remove);
    });

    lock(&harness.engine.state).receive(
        "t",
        "m1",
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    );
    wait_until(|| harness.adapter.requests.lock().unwrap().len() >= 2);
    releaser.join().unwrap();

    assert_eq!(
        harness.adapter.requests.lock().unwrap()[1].cwd,
        worktree_str
    );
    assert_eq!(harness.thread("t").branch.as_deref(), Some("feat/deferred"));
    interrupt(&harness);
    harness.wait_for_turn_end();
    let _ = git::remove_worktree(&harness.root, &worktree_str);
}

#[test]
fn pending_worktree_check_holds_fresh_sends_wakes_and_respects_compaction_eligibility() {
    let repo = git::tests::temp_repository("engine-pending-holds");
    let worktree = sibling(&repo, "held");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("pending-holds", repo.clone(), store, Vec::new());
    git::add_worktree(&harness.root, &worktree, "feat/held").unwrap();
    let worktree_str = git::normalize(&worktree.to_string_lossy());

    {
        let mut state = lock(&harness.engine.state);
        state.idle_compaction = IdleCompaction::BeforeCacheExpires;
        state.context_usages.insert(
            "t".into(),
            ContextUsage {
                used_tokens: 250_000,
                max_tokens: Some(1_000_000),
                cache_ttl_secs: Some(3600),
                cache_expires_at: Some(unix_millis() + 3_600_000),
            },
        );
        state.pending_worktree_checks.insert(
            "t".into(),
            PendingWorktreeCheck {
                turn_id: "m1".into(),
                compacts_when_idle: false,
                held: Vec::new(),
            },
        );
    }

    lock(&harness.engine.state).finish_pending_worktree_check("t", "m1");
    assert!(
        !lock(&harness.engine.state)
            .idle_compactions
            .contains_key("t")
    );

    lock(&harness.engine.state).pending_worktree_checks.insert(
        "t".into(),
        PendingWorktreeCheck {
            turn_id: "m1b".into(),
            compacts_when_idle: true,
            held: Vec::new(),
        },
    );
    lock(&harness.engine.state).finish_pending_worktree_check("t", "m1b");
    assert!(
        lock(&harness.engine.state)
            .idle_compactions
            .contains_key("t")
    );
    lock(&harness.engine.state).idle_compactions.remove("t");

    lock(&harness.engine.state).pending_worktree_checks.insert(
        "t".into(),
        PendingWorktreeCheck {
            turn_id: "m2".into(),
            compacts_when_idle: false,
            held: Vec::new(),
        },
    );
    harness.send("t", "m3", "fresh message while check runs");
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert!(lock(&harness.engine.state).holds_user_message("t"));
    {
        let mut state = lock(&harness.engine.state);
        let events = record_worktree(
            &state.model,
            "t",
            worktree_str.clone(),
            Some("feat/held".into()),
            true,
        );
        state.commit(&events, &now()).unwrap();
        state.finish_pending_worktree_check("t", "m2");
    }
    wait_until(|| !harness.adapter.requests.lock().unwrap().is_empty());
    assert_eq!(
        harness.adapter.requests.lock().unwrap()[0].cwd,
        worktree_str
    );
    interrupt(&harness);
    harness.wait_for_turn_end();

    {
        let mut state = lock(&harness.engine.state);
        state.pending_worktree_checks.insert(
            "t".into(),
            PendingWorktreeCheck {
                turn_id: "m4".into(),
                compacts_when_idle: false,
                held: Vec::new(),
            },
        );
        state.pending_wakes.insert(
            "t".into(),
            vec![Wake {
                text: "PR updated".into(),
                update: hoshi_core::PullRequestUpdate::default(),
            }],
        );
        state.deliver_pending_wakes("t");
        assert!(state.pending_wakes.contains_key("t"));
        assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
        state.finish_pending_worktree_check("t", "m4");
    }
    wait_until(|| harness.adapter.requests.lock().unwrap().len() >= 2);
    assert_eq!(
        harness.adapter.requests.lock().unwrap()[1].cwd,
        worktree_str
    );
    interrupt(&harness);
    harness.wait_for_turn_end();
    let _ = git::remove_worktree(&harness.root, &worktree_str);
}

#[test]
fn a_worktree_the_agent_only_adds_leaves_the_thread_where_it_was() {
    let repo = git::tests::temp_repository("engine-unused-worktree");
    let worktree = sibling(&repo, "later");
    let name = worktree.file_name().unwrap().to_string_lossy().into_owned();
    let script = vec![bash(&format!("git worktree add ../{name} -b chore/later"))];
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("unused-worktree", repo.clone(), store, script);
    harness.send("t", "m1", "prepare a worktree for later");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));

    git::add_worktree(&harness.root, &worktree, "chore/later").unwrap();
    std::fs::write(repo.join("notes.txt"), "plan\n").unwrap();
    interrupt(&harness);

    assert_eq!(paths_of(&turn_changes(&harness)), ["notes.txt"]);
    assert_eq!(harness.thread("t").worktree_path, None);
    assert!(worktree.is_dir());
    let _ = git::remove_worktree(&harness.root, &worktree.to_string_lossy());
}

#[test]
fn a_turn_that_moves_to_a_worktree_lists_what_it_changed_there() {
    let repo = git::tests::temp_repository("engine-moved-changes");
    commit_in(&repo.to_string_lossy(), "README.md");
    let worktree = sibling(&repo, "moved");
    git::add_worktree(&repo.to_string_lossy(), &worktree, "feat/moved").unwrap();
    let path = git::normalize(&worktree.to_string_lossy());
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("moved-changes", repo.clone(), store, Vec::new());
    harness.send("t", "m1", "work in the other worktree");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));
    std::fs::write(repo.join("stray.txt"), "root\n").unwrap();

    let entered = ProviderOutput::WorkingDirectory { path: path.clone() };
    lock(&harness.engine.state).receive("t", "m1", entered);
    let arrived = checkpoint::reference("t", "m1", Moment::Arrived(1));
    wait_until(|| checkpoint::exists(&path, &arrived));
    std::fs::write(worktree.join("work.txt"), "done\n").unwrap();
    interrupt(&harness);

    let files = turn_changes(&harness);
    assert_eq!(paths_of(&files), ["work.txt"]);
    assert_eq!(
        harness.thread("t").worktree_path.as_deref(),
        Some(path.as_str())
    );
    harness.engine.rewind_thread("t", "m1", true).unwrap();
    assert!(!worktree.join("work.txt").exists());
    assert!(repo.join("stray.txt").exists());
    let _ = git::remove_worktree(&harness.root, &path);
}

#[test]
fn files_are_never_reverted_in_another_folder_than_the_turn_s() {
    let repo = git::tests::temp_repository("engine-rewind-elsewhere");
    let worktree = sibling(&repo, "elsewhere");
    git::add_worktree(&repo.to_string_lossy(), &worktree, "feat/elsewhere").unwrap();
    let path = git::normalize(&worktree.to_string_lossy());
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("rewind-elsewhere", repo.clone(), store, Vec::new());
    harness.send("t", "m1", "change the root");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));
    std::fs::write(repo.join("root.txt"), "root\n").unwrap();
    interrupt(&harness);
    assert_eq!(paths_of(&turn_changes(&harness)), ["root.txt"]);

    harness.send("t", "m2", "now go to the worktree");
    let entered = ProviderOutput::WorkingDirectory { path: path.clone() };
    lock(&harness.engine.state).receive("t", "m2", entered);
    wait_until(|| harness.thread("t").worktree_path.is_some());
    std::fs::write(worktree.join("kept.txt"), "kept\n").unwrap();
    interrupt(&harness);
    harness.wait_for_turn_end();

    assert_eq!(
        harness.engine.rewind_thread("t", "m1", true).unwrap_err(),
        CommandError::NoCheckpoint {
            thread_id: "t".into(),
            message_id: "m1".into()
        }
    );
    assert!(worktree.join("kept.txt").exists());
    assert!(repo.join("root.txt").exists());
    let _ = git::remove_worktree(&harness.root, &path);
}

#[test]
fn a_finished_turn_lists_the_files_it_changed_and_shows_their_diff() {
    let repo = git::tests::temp_repository("engine-turn-changes");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("turn-changes", repo.clone(), store, Vec::new());
    harness.send("t", "m1", "add a file");
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| git::stdout(&harness.root, &["rev-parse", "--verify", &before]).is_ok());

    std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    let files = harness.wait_for(|event| match event {
        Event::ItemAdded { item } => match item.content {
            ItemContent::TurnChanges { files: Some(files) } => Some(files),
            _ => None,
        },
        _ => None,
    });
    let summary: Vec<_> = files
        .iter()
        .map(|file| (file.path.as_str(), file.additions))
        .collect();
    assert_eq!(summary, [("notes.txt", Some(2))]);
    let changes = harness.engine.turn_diff_files("t", "m1").unwrap();
    assert_eq!(changes.files, files);
    let diff = harness
        .engine
        .turn_file_diff("t", "m1", &changes.base, &files[0])
        .unwrap();
    assert!(diff.text.contains("+two"));
}

#[test]
fn a_rewind_goes_back_to_what_the_turn_before_ran_on() {
    let mut script = completed_turn();
    script.insert(
        2,
        ProviderOutput::ConversationCursor {
            cursor: "u-answer".into(),
        },
    );
    let harness = Harness::in_memory("rewind-model", script);
    let effort = |effort| Command::ThreadModelSet {
        thread_id: "t".into(),
        provider: DEFAULT_PROVIDER.into(),
        model: Some("opus".into()),
        effort: Some(effort),
        fast_mode: false,
        ultracode: false,
    };
    harness.engine.dispatch(effort(Effort::Medium)).unwrap();
    harness.send("t", "m1", "one");
    harness.wait_for_turn_end();
    harness.engine.dispatch(effort(Effort::High)).unwrap();
    harness.send("t", "m2", "two");
    harness.wait_for_turn_end();

    harness.engine.rewind_thread("t", "m2", false).unwrap();
    let last = harness
        .thread("t")
        .last_turn_model
        .map(|model| model.effort);
    assert_eq!(last, Some(Some(Effort::Medium)));

    harness.send("t", "m3", "two again");
    harness.wait_for_turn_end();
    let switch = match harness
        .engine
        .thread_item("t", "m3")
        .unwrap()
        .unwrap()
        .content
    {
        ItemContent::UserMessage { model_switch, .. } => {
            model_switch.map(|switch| (switch.from.effort, switch.to.effort))
        }
        _ => None,
    };
    assert_eq!(switch, Some((Some(Effort::Medium), Some(Effort::High))));
}

#[test]
fn rewinding_drops_the_message_and_resumes_the_conversation_before_it() {
    let mut script = completed_turn();
    script.insert(
        2,
        ProviderOutput::ConversationCursor {
            cursor: "u-answer".into(),
        },
    );
    let harness = Harness::in_memory("rewind", script);
    harness.send("t", "m1", "one");
    harness.wait_for_turn_end();
    harness.send("t", "m2", "two");
    harness.wait_for_turn_end();

    assert_eq!(
        harness.engine.rewind_thread("t", "m2", true).unwrap_err(),
        CommandError::NoCheckpoint {
            thread_id: "t".into(),
            message_id: "m2".into()
        }
    );
    harness.engine.rewind_thread("t", "m2", false).unwrap();

    let ids: Vec<_> = harness
        .engine
        .transcript("t", None)
        .unwrap()
        .items
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert!(ids.contains(&"m1".to_owned()));
    assert!(!ids.contains(&"m2".to_owned()));
    harness.send("t", "m3", "two again");
    harness.wait_for_turn_end();
    let requests = harness.adapter.requests.lock().unwrap();
    assert_eq!(requests[1].resume_at, None);
    assert_eq!(requests[2].resume.as_deref(), Some("s1"));
    assert_eq!(requests[2].resume_at.as_deref(), Some("u-answer"));
    drop(requests);
    assert_eq!(harness.thread("t").resume_at, None);
    assert_eq!(
        harness.engine.rewind_thread("t", "m1b", false).unwrap_err(),
        CommandError::CannotRewind {
            thread_id: "t".into(),
            message_id: "m1b".into()
        }
    );
}

fn waiting_adapter() -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter {
        requests: Mutex::new(Vec::new()),
        script: Vec::new(),
        title: None,
        responses: Arc::default(),
        steers: None,
        finishers: Mutex::default(),
    })
}

#[test]
fn files_are_not_reverted_while_another_thread_works_in_the_same_folder() {
    let harness = Harness::in_memory("rewind-shared", completed_turn());
    harness.create_thread("o", ThreadWorkspace::Local).unwrap();
    harness.send("t", "m1", "one");
    harness.wait_for_turn_end();
    harness.engine.set_adapter(Some(waiting_adapter()));
    harness.send("o", "m2", "long task");

    assert_eq!(
        harness.engine.rewind_thread("t", "m1", true).unwrap_err(),
        CommandError::ThreadBusy {
            thread_id: "o".into()
        }
    );
    harness.engine.rewind_thread("t", "m1", false).unwrap();
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "o".into(),
        })
        .unwrap();
    harness.wait_for_turn_end();
}

#[test]
fn a_message_to_a_thread_git_works_on_waits_for_that_work() {
    let harness = Harness::in_memory("op-held", completed_turn());
    let cwd = lock(&harness.engine.state).cwd("t").unwrap();
    let op = lock(&harness.engine.state).begin_op("t", &[&cwd]).unwrap();
    assert_eq!(
        lock(&harness.engine.state)
            .begin_op("t", &[&cwd])
            .err()
            .unwrap(),
        CommandError::ThreadBusy {
            thread_id: "t".into()
        }
    );

    harness.send("t", "m1", "go");
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);

    lock(&harness.engine.state).end_op(op, None).unwrap();
    harness.wait_for_turn_end();
    assert_eq!(harness.adapter.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_turn_in_a_folder_git_changes_starts_once_git_is_done() {
    let harness = Harness::in_memory("op-parked", completed_turn());
    harness.create_thread("o", ThreadWorkspace::Local).unwrap();
    let cwd = lock(&harness.engine.state).cwd("t").unwrap();
    let op = lock(&harness.engine.state).begin_op("o", &[&cwd]).unwrap();

    harness.send("t", "m1", "go");
    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    let started_on = harness.thread("t").model.clone();
    harness
        .engine
        .dispatch(Command::ThreadModelSet {
            thread_id: "t".into(),
            provider: harness.thread("t").provider.clone(),
            model: Some("chosen-while-waiting".into()),
            effort: None,
            fast_mode: false,
            ultracode: false,
        })
        .unwrap();

    lock(&harness.engine.state).end_op(op, None).unwrap();
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    let requests = harness.adapter.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].model, started_on,
        "it runs on what it started on, as its history says"
    );
}

#[test]
fn a_turn_waiting_for_git_can_be_stopped() {
    let harness = Harness::in_memory("op-parked-stop", completed_turn());
    harness.create_thread("o", ThreadWorkspace::Local).unwrap();
    let cwd = lock(&harness.engine.state).cwd("t").unwrap();
    let op = lock(&harness.engine.state).begin_op("o", &[&cwd]).unwrap();
    harness.send("t", "m1", "go");

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);
    lock(&harness.engine.state).end_op(op, None).unwrap();

    assert!(harness.adapter.requests.lock().unwrap().is_empty());
    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);
}

#[test]
fn creating_a_worktree_leaves_the_engine_free_for_other_threads() {
    let repo = git::tests::temp_repository("engine-slow-checkout");
    let hooks = repo.join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("post-checkout"), "#!/bin/sh\nsleep 2\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let hook = hooks.join("post-checkout");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let harness = Harness::new(
        "slow-checkout",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );

    let engine = &harness.engine;
    let (created_in, snapshot_in) = thread::scope(|scope| {
        let creating = scope.spawn(|| {
            let started = Instant::now();
            engine
                .dispatch(Command::ThreadCreate {
                    thread_id: "s1234567-rest".into(),
                    project_id: Some("p".into()),
                    title: String::new(),
                    workspace: ThreadWorkspace::NewWorktree,
                    provider: hoshi_core::default_provider(),
                    model: None,
                    effort: None,
                    fast_mode: false,
                    ultracode: false,
                    access_mode: AccessMode::AcceptEdits,
                    plan_mode: false,
                })
                .unwrap();
            started.elapsed()
        });
        thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        engine.snapshot();
        let snapshot_in = started.elapsed();
        (creating.join().unwrap(), snapshot_in)
    });

    assert!(created_in >= Duration::from_millis(1500), "{created_in:?}");
    assert!(snapshot_in < Duration::from_millis(500), "{snapshot_in:?}");
    assert!(harness.thread("s1234567-rest").worktree_path.is_some());
}

#[test]
fn a_parent_adopts_only_its_finished_tasks_branch() {
    let repo = git::tests::temp_repository("task-adoption");
    let harness = Harness::new(
        "task-adoption",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let parent = "p1234567-rest";
    harness
        .create_thread(parent, ThreadWorkspace::NewWorktree)
        .unwrap();
    let adapter = adapter(Some(Arc::new(Mutex::new(Vec::new()))));
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send(parent, "m1", "split the work");
    let weak = Arc::downgrade(&harness.engine.state);
    let task = delegation::delegate_task(
        &weak,
        parent,
        &serde_json::json!({"task":"prepare a change","isolation":"worktree"}),
    )
    .unwrap();
    let child = task["taskId"].as_str().unwrap();
    let branch = harness.thread(child).branch.unwrap();
    let args = serde_json::json!({"taskId":child,"branch":branch});
    assert!(task_branch::adopt(&weak, parent, &args).is_err());
    child_turn_ends(&harness, &adapter, 1);
    assert!(task_branch::adopt(&weak, "t", &args).is_err());
    let result = task_branch::adopt(&weak, parent, &args).unwrap();
    assert_eq!(harness.thread(parent).branch, Some(branch));
    assert_eq!(harness.thread(child).branch.unwrap(), result["taskBranch"]);
}

#[test]
fn a_task_in_its_own_worktree_is_created_off_the_lock() {
    let repo = git::tests::temp_repository("engine-slow-task");
    let hooks = repo.join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("post-checkout"), "#!/bin/sh\nsleep 2\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let hook = hooks.join("post-checkout");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let harness = Harness::new(
        "slow-task",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let adapter = adapter(None);
    harness.engine.set_adapter(Some(adapter.clone()));
    harness.send("t", "m1", "split the work");
    let state = Arc::downgrade(&harness.engine.state);
    let engine = &harness.engine;

    let (task, snapshot_in) = thread::scope(|scope| {
        let delegating = scope.spawn(|| {
            let arguments =
                serde_json::json!({ "task": "count the files", "isolation": "worktree" });
            delegation::delegate_task(&state, "t", &arguments).unwrap()
        });
        thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        engine.snapshot();
        let snapshot_in = started.elapsed();
        (delegating.join().unwrap(), snapshot_in)
    });

    assert!(snapshot_in < Duration::from_millis(500), "{snapshot_in:?}");
    let child = harness.thread(task["taskId"].as_str().unwrap());
    assert_eq!(child.parent_thread_id.as_deref(), Some("t"));
    let worktree = child.worktree_path.unwrap();
    assert!(Path::new(&worktree).is_dir());
    let requests = adapter.requests.lock().unwrap();
    assert_eq!(requests[1].cwd, worktree);
    assert_eq!(requests[1].prompt, "count the files");
}

#[test]
fn a_wake_for_a_released_thread_creates_its_worktree_again() {
    let repo = git::tests::temp_repository("engine-wake-released");
    let harness = Harness::new(
        "wake-released",
        repo,
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    harness
        .create_thread("r1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("r1234567-rest").worktree_path.unwrap();
    harness.engine.release_worktree("r1234567-rest").unwrap();
    assert!(!Path::new(&worktree).exists());
    let pull_request = hoshi_core::PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Work".into(),
        url: "https://github.com/o/r/pull/7".into(),
        author: Some("me".into()),
        head_branch: "hoshi/r1234567".into(),
        head_sha: Some("abc1234".into()),
        base_branch: "main".into(),
        state: hoshi_core::PullRequestState::Open,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-07T12:00:00Z".into(),
    };
    lock(&harness.engine.state).pull_requests.record(
        "r1234567-rest",
        ForgeKind::Github,
        Ok(Some(pull_request.clone())),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );
    lock(&harness.engine.state)
        .call_tool(
            "r1234567-rest",
            "watch_pull_request",
            &serde_json::json!({}),
        )
        .unwrap();
    let detail = hoshi_core::PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "id".into(),
        repository: "o/r".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks: vec![hoshi_core::PullRequestCheck {
            name: "lint".into(),
            state: hoshi_core::ChecksState::Failing,
            skipped: false,
            url: None,
        }],
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    };

    lock(&harness.engine.state).observe_watch(
        "r1234567-rest",
        ForgeKind::Github,
        &pull_request,
        &detail,
        Some("me".into()),
    );

    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(Path::new(&worktree).is_dir());
    let requests = harness.adapter.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().cwd, worktree);
}

#[track_caller]
fn wait_until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn an_existing_worktree_the_agent_enters_is_adopted_and_never_removed() {
    let repo = git::tests::temp_repository("engine-adopt-worktree");
    let worktree = repo.with_extension("adopt-wt");
    let _ = std::fs::remove_dir_all(&worktree);
    git::add_worktree(&repo.to_string_lossy(), &worktree, "feat/mine").unwrap();
    let path = git::normalize(&worktree.to_string_lossy());
    let script = vec![
        ProviderOutput::WorkingDirectory { path: path.clone() },
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    ];
    let harness = Harness::new(
        "adopt-worktree",
        repo,
        Store::open_in_memory().unwrap(),
        script,
    );

    harness.send("t", "m1", "work in my worktree");
    harness.wait_for_turn_end();
    wait_until(|| harness.thread("t").worktree_path.is_some());

    let thread = harness.thread("t");
    assert_eq!(thread.worktree_path.as_deref(), Some(path.as_str()));
    assert_eq!(thread.branch.as_deref(), Some("feat/mine"));
    assert!(thread.worktree_adopted);
    assert_eq!(
        harness.engine.release_worktree("t").unwrap_err(),
        CommandError::WorktreeAdopted {
            thread_id: "t".into()
        }
    );
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(worktree.is_dir());
    let _ = git::remove_worktree(&harness.root, &path);
}

#[test]
fn a_branch_read_in_the_folder_a_thread_left_is_not_recorded() {
    let repo = git::tests::temp_repository("engine-stale-branch");
    let worktree = repo.with_extension("stale-wt");
    let _ = std::fs::remove_dir_all(&worktree);
    git::add_worktree(&repo.to_string_lossy(), &worktree, "feat/mine").unwrap();
    let path = git::normalize(&worktree.to_string_lossy());
    let script = vec![
        ProviderOutput::WorkingDirectory { path: path.clone() },
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    ];
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("stale-branch", repo, store, script);
    harness.send("t", "m1", "work in my worktree");
    harness.wait_for_turn_end();
    wait_until(|| harness.thread("t").worktree_path.is_some());

    let plan = lock(&harness.engine.state).plan_branch_read(
        "t",
        &harness.root,
        Some("feat/mine"),
        Some("main".into()),
        false,
        Some("main".into()),
    );

    assert!(matches!(plan, state::BranchRead::Retry));
    assert_eq!(harness.thread("t").branch.as_deref(), Some("feat/mine"));
    let _ = git::remove_worktree(&harness.root, &path);
}

#[test]
fn leaving_the_worktree_brings_the_thread_back_to_the_project_root() {
    let repo = git::tests::temp_repository("engine-leave-worktree");
    let worktree = repo.with_extension("leave-wt");
    let _ = std::fs::remove_dir_all(&worktree);
    git::add_worktree(&repo.to_string_lossy(), &worktree, "feat/leave").unwrap();
    let path = git::normalize(&worktree.to_string_lossy());
    let root = git::normalize(&repo.to_string_lossy());
    let script = vec![
        ProviderOutput::WorkingDirectory { path: path.clone() },
        ProviderOutput::WorkingDirectory { path: root },
        ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    ];
    let harness = Harness::new(
        "leave-worktree",
        repo,
        Store::open_in_memory().unwrap(),
        script,
    );

    harness.send("t", "m1", "go in and out");
    harness.wait_for_turn_end();
    wait_until(|| lock(&harness.engine.state).session_moves.is_empty());
    // The root's branch is read in the background once the turn ends.
    wait_until(|| harness.thread("t").branch.is_some());

    let thread = harness.thread("t");
    assert_eq!(thread.worktree_path, None);
    assert_eq!(thread.branch.as_deref(), Some("main"));
    assert!(!thread.worktree_adopted);
    let _ = git::remove_worktree(&harness.root, &path);
}

#[test]
fn a_worktree_created_mid_turn_is_attached_before_the_turn_ends() {
    let repo = git::tests::temp_repository("engine-live-worktree");
    let worktree = repo.with_extension("live-wt");
    let _ = std::fs::remove_dir_all(&worktree);
    let folder = worktree.to_string_lossy().into_owned();
    let script = vec![
        bash(&format!("git worktree add {folder} -b chore/deps")),
        bash(&format!("cd {folder} && cargo update")),
    ];
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("live-worktree", repo, store, script);
    harness.send("t", "m1", "make a worktree and keep going");
    wait_until(|| {
        lock(&harness.engine.state)
            .watcher
            .as_ref()
            .is_some_and(|watcher| watcher.watches_any())
    });

    git::add_worktree(&harness.root, &worktree, "chore/deps").unwrap();

    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    let attached = std::iter::from_fn(|| {
        let left = deadline.saturating_duration_since(Instant::now());
        harness.events.recv_timeout(left).ok()
    })
    .find_map(|event| match event {
        Event::ThreadWorktreeAttached { branch, .. } => Some(branch),
        _ => None,
    });
    assert_eq!(attached, Some(Some("chore/deps".into())));
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    let _ = git::remove_worktree(&harness.root, &worktree.to_string_lossy());
}

#[test]
fn a_local_thread_records_the_branch_of_the_project_root() {
    let repo = git::tests::temp_repository("engine-branch");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("branch", repo, store, Vec::new());

    let branch = harness.wait_for(|event| match event {
        Event::ThreadBranchSet { branch, .. } => Some(branch),
        _ => None,
    });

    assert_eq!(branch.as_deref(), Some("main"));
}

#[test]
fn an_idle_local_thread_keeps_its_branch_when_the_root_switches() {
    let repo = git::tests::temp_repository("engine-root-switch");
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("root-switch", repo, store, Vec::new());
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    harness
        .create_thread("w1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("w1234567-rest").worktree_path.unwrap();

    source_control::create_branch(&harness.root, "fix").unwrap();
    source_control::create_branch(&worktree, "other").unwrap();
    refresh_projects(
        &Arc::downgrade(&harness.engine.state),
        &[ProjectGitChange {
            project_id: "p".into(),
            config_changed: false,
        }],
    );

    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
    assert_eq!(
        harness.thread("w1234567-rest").branch.as_deref(),
        Some("other")
    );
    assert_eq!(
        harness.engine.snapshot().project_branches,
        vec![hoshi_core::ProjectBranch {
            project_id: "p".into(),
            branch: Some("fix".into()),
        }]
    );
    let _ = git::remove_worktree(&harness.root, &worktree);
}

#[test]
fn a_worktree_needs_a_git_repository() {
    let harness = Harness::in_memory("no-git", Vec::new());

    let error = harness
        .create_thread("w", ThreadWorkspace::NewWorktree)
        .unwrap_err();

    assert!(matches!(error, CommandError::NotAGitRepository { .. }));
}

#[test]
fn changes_outside_a_git_repository_say_there_is_none() {
    let harness = Harness::in_memory("no-git-changes", Vec::new());

    for scope in [DiffScope::Uncommitted, DiffScope::Branch] {
        let error = harness.engine.thread_diff_files("t", scope).unwrap_err();
        assert!(matches!(error, CommandError::NotAGitRepository { .. }));
    }
}

/// One agent process the test speaks for, kept after its turns while it says so.
#[derive(Default)]
struct KeptProcess {
    sink: Mutex<Option<OutputSink>>,
    spawned: Mutex<usize>,
    lingers: Mutex<bool>,
    awaits_work: Mutex<bool>,
    may_wake: Mutex<bool>,
    /// Whether a next turn may run in it.
    takes_turns: Mutex<bool>,
    /// Why not, when it may not.
    misfit: Mutex<Option<ProcessMisfit>>,
    continued: Mutex<Vec<String>>,
    /// What each turn asked of suggestions.
    suggesting: Mutex<Vec<PromptSuggestions>>,
    /// The folder each next turn asked to run in.
    continued_in: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
    moved: Mutex<Vec<String>>,
    closed: Mutex<bool>,
}

impl KeptProcess {
    fn report(&self, output: ProviderOutput) {
        let mut sink = self.sink.lock().unwrap().take().unwrap();
        sink(output);
        *self.sink.lock().unwrap() = Some(sink);
    }
}

struct KeptAdapter(Arc<KeptProcess>);

struct KeptTurn(Arc<KeptProcess>);

impl RunningTurn for KeptTurn {
    fn interrupt(&self) {}

    fn respond(&self, _request_id: &str, _response: &RequestResponse) {}

    fn stop_background_task(&self, task_id: &str) {
        self.0.stopped.lock().unwrap().push(task_id.to_owned());
    }

    fn await_background_tasks(&self, task_ids: &[String], _awaited: bool) -> Option<Vec<String>> {
        Some(
            task_ids
                .iter()
                .filter(|task_id| *task_id == "b1")
                .cloned()
                .collect(),
        )
    }

    fn lingers(&self) -> bool {
        *self.0.lingers.lock().unwrap()
    }

    fn awaits_work(&self) -> bool {
        *self.0.awaits_work.lock().unwrap()
    }

    fn may_wake(&self) -> bool {
        *self.0.may_wake.lock().unwrap()
    }

    fn continue_with(&self, request: &TurnRequest) -> Result<(), ProcessMisfit> {
        if !*self.0.takes_turns.lock().unwrap() {
            return Err(self
                .0
                .misfit
                .lock()
                .unwrap()
                .unwrap_or(ProcessMisfit::Model));
        }
        self.0
            .continued
            .lock()
            .unwrap()
            .push(request.prompt.clone());
        self.0
            .suggesting
            .lock()
            .unwrap()
            .push(request.prompt_suggestions);
        self.0
            .continued_in
            .lock()
            .unwrap()
            .push(request.cwd.clone());
        Ok(())
    }

    fn moved_to(&self, cwd: &str) {
        self.0.moved.lock().unwrap().push(cwd.to_owned());
    }

    fn close(&self) {
        *self.0.closed.lock().unwrap() = true;
    }
}

impl ProviderAdapter for KeptAdapter {
    fn provider(&self) -> &'static str {
        hoshi_core::DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        self.0
            .suggesting
            .lock()
            .unwrap()
            .push(request.prompt_suggestions);
        *self.0.spawned.lock().unwrap() += 1;
        *self.0.sink.lock().unwrap() = Some(sink);
        Ok(Box::new(KeptTurn(self.0.clone())))
    }
}

fn dev_server() -> BackgroundTask {
    BackgroundTask {
        task_id: "b1".into(),
        tool_call_id: Some("toolu_1".into()),
        description: "Start the dev server".into(),
        started_at: 1,
    }
}

/// Thread `t`'s first turn starts the dev server and completes, leaving it running.
fn leave_dev_server_running(name: &str) -> (Harness, Arc<KeptProcess>) {
    let harness = Harness::in_memory(name, Vec::new());
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        ..KeptProcess::default()
    });
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "start the dev server");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    });
    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![dev_server()],
        waiting: false,
    });
    *process.lingers.lock().unwrap() = true;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    (harness, process)
}

#[test]
fn a_message_to_a_thread_awaiting_its_commands_runs_in_its_process_no_longer_waiting() {
    let (harness, process) = leave_dev_server_running("awaited-continue");
    lock(&harness.engine.state)
        .lingering
        .get_mut("t")
        .unwrap()
        .background
        .as_mut()
        .unwrap()
        .waiting = true;

    harness.send("t", "m2", "meanwhile, say hi");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert_eq!(*process.continued.lock().unwrap(), ["meanwhile, say hi"]);
    let state = lock(&harness.engine.state);
    let background = state.turns["t"].background.as_ref().unwrap();
    assert!(!background.waiting);
    assert_eq!(background.tasks, [dev_server()]);
}

#[test]
fn a_turn_after_the_account_changed_under_the_last_one_runs_in_another_process() {
    let harness = Harness::in_memory("outdated-process", Vec::new());
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        lingers: Mutex::new(true),
        ..KeptProcess::default()
    });
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    let turn = |id: &str, prompt: &str| {
        harness.send("t", id, prompt);
        harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    };
    let end = || {
        process.report(ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        });
        assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    };
    turn("m1", "hi");
    harness.engine.forget_models(DEFAULT_PROVIDER);
    end();

    turn("m2", "again");
    assert!(process.continued.lock().unwrap().is_empty());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
    end();

    turn("m3", "once more");
    assert_eq!(*process.continued.lock().unwrap(), ["once more"]);
}

#[test]
fn a_message_after_the_account_changed_replaces_a_process_that_only_awaits_a_scheduled_run() {
    let (harness, process) = leave_dev_server_running("outdated-scheduled");
    *process.awaits_work.lock().unwrap() = true;
    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    harness.engine.forget_models(DEFAULT_PROVIDER);
    assert!(!*process.closed.lock().unwrap());

    harness.send("t", "m2", "meanwhile, say hi");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert!(*process.closed.lock().unwrap());
    assert!(process.continued.lock().unwrap().is_empty());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
    assert!(lock(&harness.engine.state).outdated_processes.is_empty());
}

#[test]
fn a_process_that_ended_is_no_longer_outdated() {
    let (harness, _process) = leave_dev_server_running("outdated-ended");
    harness.engine.forget_models(DEFAULT_PROVIDER);
    assert!(lock(&harness.engine.state).outdated_processes.contains("t"));

    lock(&harness.engine.state).close_lingering("t");

    assert!(lock(&harness.engine.state).outdated_processes.is_empty());
}

/// Thread `t` on `database` left the dev server running and hoshi quit, `awaited` when
/// its agent waited for it.
fn quit_with_dev_server_running(name: &str, database: &Path, awaited: bool) {
    let dir = database.parent().unwrap().to_owned();
    let harness = Harness::new(name, dir, Store::open(database).unwrap(), Vec::new());
    let process = Arc::new(KeptProcess::default());
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "start the dev server");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    });
    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![dev_server()],
        waiting: false,
    });
    if awaited {
        let arguments = serde_json::json!({ "backgroundTaskIds": ["b1"] });
        lock(&harness.engine.state)
            .call_tool("t", background::TOOL, &arguments)
            .unwrap();
    }
    *process.lingers.lock().unwrap() = true;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    harness.wait_for_turn_end();
    harness.engine.end_agents();
    assert!(*process.closed.lock().unwrap());
}

#[test]
fn a_turn_quitting_cut_short_goes_on_though_its_agent_said_it_stopped() {
    let database = scratch_dir("quit-mid-turn").join("state.sqlite");
    let dir = database.parent().unwrap().to_owned();
    let harness = Harness::new(
        "quit-mid-turn",
        dir,
        Store::open(&database).unwrap(),
        Vec::new(),
    );
    let process = Arc::new(KeptProcess::default());
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "refactor it");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    });
    session_started(&harness);

    harness.engine.end_agents();
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Interrupted,
    });
    drop(harness);

    let (engine, adapter, events) = reopen("quit-mid-turn", &database);
    engine.continue_cut_threads();
    let turn_id = wait_for_turn_start(&engine, &events);
    let requests = adapter.requests.lock().unwrap().clone();
    assert_eq!(requests[0].resume.as_deref(), Some("s1"));
    assert_eq!(requests[0].prompt, recovery::CONTINUE_PROMPT);
    assert_eq!(
        resumption(&engine, &turn_id),
        Some(hoshi_core::Resumption::Restart)
    );
}

#[test]
fn a_command_the_agent_waited_for_that_quitting_ended_has_it_go_on() {
    let database = scratch_dir("quit-awaited").join("state.sqlite");
    quit_with_dev_server_running("quit-awaited", &database, true);

    let (engine, adapter, events) = reopen("quit-awaited", &database);
    engine.continue_cut_threads();
    let turn_id = wait_for_turn_start(&engine, &events);
    assert_eq!(
        resumption(&engine, &turn_id),
        Some(hoshi_core::Resumption::RestartEndedWork)
    );

    assert_eq!(
        prompts(&adapter),
        [format!(
            "{}
- shell: Start the dev server (id b1)",
            recovery::CUT_WORK_NOTE
        )]
    );
    assert_eq!(
        adapter.requests.lock().unwrap()[0].resume.as_deref(),
        Some("s1")
    );
}

#[test]
fn quitting_ends_the_commands_left_running_and_the_next_message_says_so() {
    let database = scratch_dir("quit-kept").join("state.sqlite");
    quit_with_dev_server_running("quit-kept", &database, false);

    let (engine, adapter, events) = reopen("quit-kept", &database);
    engine.continue_cut_threads();
    assert!(adapter.requests.lock().unwrap().is_empty());
    engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "m2".into(),
            text: "is it up?".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    wait_for_turn_start(&engine, &events);

    assert_eq!(
        prompts(&adapter),
        [format!(
            "{}
- shell: Start the dev server (id b1)

User message:
is it up?",
            recovery::CUT_WORK_NOTE
        )]
    );
}

fn running_in_background(harness: &Harness) -> Vec<ThreadBackgroundTasks> {
    harness.engine.snapshot().background_tasks
}

/// The commands the app was last told run in the background, since it was last asked.
fn told_running(harness: &Harness) -> Option<Vec<BackgroundTask>> {
    harness
        .backgrounds
        .try_iter()
        .last()
        .map(|background| background.tasks)
}

#[test]
fn a_retry_clears_once_the_answer_starts_streaming() {
    let harness = Harness::in_memory("retry-stream", Vec::new());
    let process = Arc::new(KeptProcess::default());
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "go");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    process.report(ProviderOutput::Retrying {
        attempt: 1,
        max_attempts: Some(10),
        retry_in_ms: Some(500),
        error: Some("overloaded".into()),
    });
    let retry = harness.wait_for(|event| match event {
        Event::TurnRetrying { retry, .. } => Some(retry),
        _ => None,
    });
    assert_eq!(retry.map(|retry| retry.attempt), Some(1));

    process.report(ProviderOutput::TextDelta {
        item_id: "a1".into(),
        delta: "Hi".into(),
    });
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    let cleared = harness.wait_for(|event| match event {
        Event::TurnRetrying { retry, .. } => Some(retry.is_none()),
        Event::TurnCompleted { .. } => Some(false),
        _ => None,
    });
    assert!(cleared, "the retry outlived the streamed answer");
    let recovered = harness.wait_for(|event| match event {
        Event::ItemAdded { item } => match item.content {
            ItemContent::ProviderRecovered {
                attempt,
                max_attempts,
            } => Some(Some((attempt, max_attempts))),
            _ => None,
        },
        Event::TurnCompleted { .. } => Some(None),
        _ => None,
    });
    assert_eq!(recovered, Some((1, Some(10))));
}

#[test]
fn a_turn_that_leaves_a_command_running_ends_and_its_process_takes_the_next_message() {
    let (harness, process) = leave_dev_server_running("kept-process");

    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);
    assert_eq!(
        running_in_background(&harness),
        [ThreadBackgroundTasks {
            thread_id: "t".into(),
            tasks: vec![dev_server()],
            waiting: false,
        }]
    );

    harness.send("t", "m2", "is it up?");
    let started = harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } => Some(turn_id),
        _ => None,
    });
    assert_eq!(started, "m2");
    assert_eq!(*process.spawned.lock().unwrap(), 1);
    assert_eq!(*process.continued.lock().unwrap(), ["is it up?"]);

    process.report(ProviderOutput::AssistantMessage {
        item_id: "a2".into(),
        text: "It is.".into(),
    });
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert_eq!(running_in_background(&harness).len(), 1);
}

#[test]
fn a_command_left_running_that_ends_wakes_the_agent_in_a_turn_of_its_own() {
    let (harness, process) = leave_dev_server_running("kept-process-wake");

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    process.report(ProviderOutput::Woke);
    let woken = harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } => Some(turn_id),
        _ => None,
    });
    assert_ne!(woken, "m1");
    assert_eq!(harness.thread("t").status, ThreadStatus::Working);
    process.report(ProviderOutput::BackgroundTaskEnded {
        task_id: "b1".into(),
        tool_use_id: Some("toolu_1".into()),
        failed: true,
    });
    *process.lingers.lock().unwrap() = false;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);

    let items = harness.engine.transcript("t", None).unwrap().items;
    assert!(
        items
            .iter()
            .any(|item| item.id == format!("{woken}:ended:b1"))
    );
    assert!(running_in_background(&harness).is_empty());
    assert!(lock(&harness.engine.state).lingering.is_empty());
}

#[test]
fn a_turn_in_a_process_still_up_shows_no_startup() {
    let (harness, process) = leave_dev_server_running("kept-process-startup");
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
    let said = |text: &str| ProviderOutput::TextDelta {
        item_id: "a".into(),
        delta: text.into(),
    };

    harness.send("t", "m2", "and now?");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(said("Sure"));
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);

    process.report(ProviderOutput::Woke);
    process.report(said("It ended"));
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(
        harness.startups.try_recv().is_err(),
        "it never started up again"
    );
}

/// Thread `t`'s first turn completes with nothing left running, and its process stays.
fn leave_process_waiting(name: &str) -> (Harness, Arc<KeptProcess>) {
    let harness = Harness::in_memory(name, Vec::new());
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        lingers: Mutex::new(true),
        ..KeptProcess::default()
    });
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "hello");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    process.report(ProviderOutput::SessionStarted {
        session_id: "s1".into(),
    });
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
    (harness, process)
}

#[test]
fn a_process_kept_with_nothing_running_takes_the_next_message() {
    let (harness, process) = leave_process_waiting("kept-process-idle");
    assert!(!lock(&harness.engine.state).keeps_agents_busy(hoshi_core::DEFAULT_PROVIDER));

    harness.send("t", "m2", "and now?");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert_eq!(*process.spawned.lock().unwrap(), 1);
    assert_eq!(*process.continued.lock().unwrap(), ["and now?"]);
    assert!(harness.startups.try_recv().is_err(), "it was already up");
}

#[test]
fn a_kept_process_that_cannot_take_the_next_message_gives_way_to_a_new_one() {
    let (harness, process) = leave_process_waiting("kept-process-misfit");
    *process.takes_turns.lock().unwrap() = false;

    harness.send("t", "m2", "and now?");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert!(*process.closed.lock().unwrap());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
    assert_eq!(
        harness
            .startups
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .phase,
        Some(StartupPhase::Starting)
    );
}

#[test]
fn a_process_kept_only_for_a_next_turn_is_ended_after_two_minutes_or_when_its_adapter_changes() {
    let (harness, process) = leave_process_waiting("kept-process-two-minutes");
    let now = SystemTime::now();
    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(60));
    assert!(!*process.closed.lock().unwrap());
    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(3 * 60));
    assert!(*process.closed.lock().unwrap());

    let (harness, process) = leave_process_waiting("kept-process-adapter");
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    assert!(*process.closed.lock().unwrap());

    let (harness, process) = leave_dev_server_running("kept-process-adapter-busy");
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    assert!(!*process.closed.lock().unwrap(), "its dev server runs");
    assert!(lock(&harness.engine.state).keeps_agents_busy(hoshi_core::DEFAULT_PROVIDER));
}

#[test]
fn a_step_of_starting_up_told_after_the_first_output_is_not_shown() {
    let harness = Harness::in_memory(
        "startup-late",
        vec![
            ProviderOutput::CompactionStarted { id: None },
            ProviderOutput::Startup {
                phase: Some(StartupPhase::Connecting),
            },
        ],
    );
    harness.send("t", "m1", "first");
    assert_eq!(
        startup_phases(&harness),
        [Some(StartupPhase::Starting), None]
    );
    finish(&harness.adapter, 0, TurnOutcome::Completed);
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
    assert!(harness.startups.try_recv().is_err(), "it ended once");
}

#[test]
fn a_task_that_answered_keeps_its_process_only_for_what_it_left_running() {
    let ends = |background: bool| {
        let harness = Harness::in_memory("kept-process-task", Vec::new());
        let process = Arc::new(KeptProcess {
            lingers: Mutex::new(true),
            ..KeptProcess::default()
        });
        harness
            .engine
            .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
        harness.send("t", "m1", "split the work");
        harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
        let task = delegate(&harness, serde_json::json!({ "task": "count the files" }));
        let child = task["taskId"].as_str().unwrap().to_owned();
        if background {
            process.report(ProviderOutput::BackgroundTasks {
                tasks: vec![dev_server()],
                waiting: false,
            });
        }
        process.report(ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        });
        harness.wait_for_turn_end();
        let kept = lock(&harness.engine.state).lingering.contains_key(&child);
        (kept, *process.closed.lock().unwrap())
    };

    assert_eq!(ends(false), (false, true));
    assert_eq!(ends(true), (true, false));
}

#[test]
fn a_task_s_kept_process_goes_moments_after_nothing_is_due_in_it() {
    let quiet = |may_wake: bool| {
        let harness = Harness::in_memory("kept-process-task-done", Vec::new());
        let process = Arc::new(KeptProcess {
            lingers: Mutex::new(true),
            ..KeptProcess::default()
        });
        harness
            .engine
            .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
        harness.send("t", "m1", "split the work");
        harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
        delegate(&harness, serde_json::json!({ "task": "count the files" }));
        process.report(ProviderOutput::BackgroundTasks {
            tasks: vec![dev_server()],
            waiting: false,
        });
        process.report(ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed,
        });
        harness.wait_for_turn_end();
        process.report(ProviderOutput::BackgroundTasks {
            tasks: Vec::new(),
            waiting: false,
        });
        *process.may_wake.lock().unwrap() = may_wake;
        let now = SystemTime::now();
        lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(10));
        let soon = *process.closed.lock().unwrap();
        lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(3 * 60));
        (soon, *process.closed.lock().unwrap())
    };

    assert_eq!(quiet(false), (true, true));
    assert_eq!(quiet(true), (false, true), "its agent may still answer");
}

#[test]
fn a_message_that_joins_the_agent_as_it_wakes_takes_in_what_woke_it() {
    let (harness, process) = leave_dev_server_running("kept-process-wake-joined");

    harness.send("t", "m2", "is it up?");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m2" => Some(()),
        _ => None,
    });
    process.report(ProviderOutput::Woke);
    process.report(ProviderOutput::BackgroundTaskEnded {
        task_id: "b1".into(),
        tool_use_id: Some("toolu_1".into()),
        failed: false,
    });
    process.report(ProviderOutput::AssistantMessage {
        item_id: "a2".into(),
        text: "It stopped; restarting it.".into(),
    });
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);

    let items = harness.engine.transcript("t", None).unwrap().items;
    let ended: Vec<_> = items
        .iter()
        .filter(|item| item.id.ends_with(":ended:b1"))
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ended, ["m2:ended:b1"]);
    assert_eq!(harness.thread("t").status, ThreadStatus::Idle);
}

#[test]
fn a_message_joining_a_kept_process_whose_commands_ended_shows_none_running() {
    let (harness, _process) = leave_dev_server_running("kept-process-ended-join");
    harness.engine.state.lock().unwrap().receive_from(
        "t",
        1,
        ProviderOutput::BackgroundTasks {
            tasks: Vec::new(),
            waiting: false,
        },
    );

    harness.send("t", "m2", "is it still up?");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m2" => Some(()),
        _ => None,
    });

    assert!(running_in_background(&harness).is_empty());
    assert!(lock(&harness.engine.state).turns["t"].background.is_none());
}

#[test]
fn a_kept_process_takes_the_next_message_in_the_worktree_its_agent_moved_to() {
    let repo = git::tests::temp_repository("engine-kept-worktree");
    commit_in(&repo.to_string_lossy(), "README.md");
    let worktree = sibling(&repo, "5678");
    let name = worktree.file_name().unwrap().to_string_lossy().into_owned();
    let store = Store::open_in_memory().unwrap();
    let harness = Harness::new("kept-worktree", repo.clone(), store, Vec::new());
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        ..KeptProcess::default()
    });
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.send("t", "m1", "fix ticket 5678 in a worktree of its own");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let before = checkpoint::reference("t", "m1", Moment::Before);
    wait_until(|| checkpoint::exists(&harness.root, &before));

    git::add_worktree(&harness.root, &worktree, "fix/5678").unwrap();
    process.report(bash(&format!(
        "git worktree add ../{name} -b fix/5678 main"
    )));
    process.report(bash(&format!("cd ../{name} && npm run dev")));
    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![dev_server()],
        waiting: false,
    });
    *process.lingers.lock().unwrap() = true;
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });

    let expected = git::normalize(&worktree.to_string_lossy());
    harness.wait_for(|event| matches!(event, Event::ThreadWorktreeAttached { .. }).then_some(()));
    wait_until(|| !process.moved.lock().unwrap().is_empty());
    assert_eq!(
        *process.moved.lock().unwrap(),
        std::slice::from_ref(&expected)
    );

    harness.send("t", "m2", "is it up?");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m2" => Some(()),
        _ => None,
    });
    assert_eq!(*process.continued_in.lock().unwrap(), [expected]);
    assert_eq!(*process.spawned.lock().unwrap(), 1);
    interrupt(&harness);
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Interrupted,
    });
    harness.wait_for_turn_end();
    let _ = git::remove_worktree(&harness.root, &git::normalize(&worktree.to_string_lossy()));
}

#[test]
fn a_worktree_found_after_another_turn_took_the_thread_is_not_told_to_its_process() {
    let (harness, process) = leave_dev_server_running("kept-process-stale-move");

    lock(&harness.engine.state).agent_moved("t", "m0", "/home/dev/shop-old");
    lock(&harness.engine.state).agent_moved("t", "m1", "/home/dev/shop-1234");

    assert_eq!(*process.moved.lock().unwrap(), ["/home/dev/shop-1234"]);
}

#[test]
fn a_process_kept_between_turns_is_forgotten_once_it_ends() {
    let (harness, process) = leave_dev_server_running("kept-process-ends");

    process.report(ProviderOutput::ProcessEnded);

    assert!(running_in_background(&harness).is_empty());
    assert!(lock(&harness.engine.state).lingering.is_empty());
    harness.send("t", "m2", "again");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    assert_eq!(*process.spawned.lock().unwrap(), 2);
}

#[test]
fn a_command_left_running_can_be_stopped_between_turns() {
    let (harness, process) = leave_dev_server_running("kept-process-stop");

    harness
        .engine
        .dispatch(Command::BackgroundTaskStop {
            thread_id: "t".into(),
            task_id: "b1".into(),
        })
        .unwrap();

    assert_eq!(*process.stopped.lock().unwrap(), ["b1"]);
}

#[test]
fn stopping_a_resting_thread_stops_every_command_it_left_running() {
    let (harness, process) = leave_dev_server_running("kept-process-thread-stop");
    let watcher = BackgroundTask {
        task_id: "b2".into(),
        tool_call_id: Some("toolu_2".into()),
        description: "Watch the tests".into(),
        started_at: 2,
    };
    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![dev_server(), watcher],
        waiting: false,
    });

    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();

    assert_eq!(*process.stopped.lock().unwrap(), ["b1", "b2"]);
    assert!(!*process.closed.lock().unwrap());
    assert_eq!(harness.thread("t").active_turn_id, None);
}

#[test]
fn a_stopped_command_no_longer_shows_running_though_its_process_is_kept() {
    let (harness, process) = leave_dev_server_running("kept-process-stopped-roster");
    harness
        .engine
        .dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        })
        .unwrap();
    assert_eq!(told_running(&harness), Some(vec![dev_server()]));

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });

    assert_eq!(told_running(&harness), Some(Vec::new()));
    assert!(running_in_background(&harness).is_empty());
    assert!(!*process.closed.lock().unwrap());
}

#[test]
fn a_command_its_agent_will_wake_for_shows_running_until_it_does() {
    let (harness, process) = leave_dev_server_running("kept-process-ended-roster");
    *process.may_wake.lock().unwrap() = true;
    assert_eq!(told_running(&harness), Some(vec![dev_server()]));

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    assert_eq!(told_running(&harness), None);
    assert_eq!(running_in_background(&harness).len(), 1);

    process.report(ProviderOutput::Woke);
    assert_eq!(told_running(&harness), Some(Vec::new()));
    assert!(running_in_background(&harness).is_empty());
}

#[test]
fn a_resting_thread_whose_commands_ended_has_nothing_to_stop() {
    let (harness, process) = leave_dev_server_running("kept-process-nothing-to-stop");
    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });

    assert_eq!(
        harness.engine.dispatch(Command::TurnInterrupt {
            thread_id: "t".into(),
        }),
        Err(CommandError::ThreadNotWorking {
            thread_id: "t".into()
        })
    );
    assert!(process.stopped.lock().unwrap().is_empty());
}

#[test]
fn a_next_message_the_kept_process_cannot_take_waits_for_its_commands_to_end() {
    let (harness, process) = leave_dev_server_running("kept-process-refuses");
    *process.takes_turns.lock().unwrap() = false;

    harness.send("t", "m2", "now with another model");
    assert_eq!(
        harness.wait_for_turn_end(),
        TurnOutcome::Failed {
            reason: TurnFailure::BackgroundWorkRunning {
                misfit: Some(ProcessMisfit::Model)
            }
        }
    );
    assert!(!*process.closed.lock().unwrap());
    assert_eq!(*process.spawned.lock().unwrap(), 1);
    assert_eq!(running_in_background(&harness).len(), 1);

    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    harness.send("t", "m3", "now with another model");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m3" => Some(()),
        _ => None,
    });

    assert!(*process.closed.lock().unwrap());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
    assert!(running_in_background(&harness).is_empty());
}

#[test]
fn a_message_refused_over_instructions_runs_in_a_new_process_though_a_command_reads_as_running() {
    let (harness, process) = leave_dev_server_running("kept-process-instructions");
    *process.takes_turns.lock().unwrap() = false;
    *process.misfit.lock().unwrap() = Some(ProcessMisfit::Instructions);

    harness.send("t", "m2", "what is left?");
    harness.wait_for(|event| match event {
        Event::TurnStarted { turn_id, .. } if turn_id == "m2" => Some(()),
        _ => None,
    });

    assert!(*process.closed.lock().unwrap());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
    assert!(running_in_background(&harness).is_empty());
}

#[test]
fn archiving_or_deleting_a_thread_ends_the_process_its_turn_kept() {
    let (harness, process) = leave_dev_server_running("kept-process-archive");
    harness
        .engine
        .dispatch(Command::ThreadArchive {
            thread_id: "t".into(),
            archived: true,
        })
        .unwrap();
    assert!(*process.closed.lock().unwrap());
    assert!(running_in_background(&harness).is_empty());

    let (harness, process) = leave_dev_server_running("kept-process-delete");
    harness
        .engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    assert!(*process.closed.lock().unwrap());
    assert!(lock(&harness.engine.state).lingering.is_empty());
}

#[test]
fn the_process_of_the_open_thread_waits_longer_for_its_next_turn() {
    let (harness, process) = leave_process_waiting("kept-process-open");
    let now = SystemTime::now();
    let end_idle = |minutes: u64| {
        lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(minutes * 60));
        *process.closed.lock().unwrap()
    };

    harness.engine.show_thread(Some("t".into()));
    assert!(!end_idle(7));
    assert!(end_idle(9));

    for (name, next) in [("other", Some("other".to_owned())), ("draft", None)] {
        let (harness, process) = leave_process_waiting(&format!("kept-process-left-{name}"));
        harness.engine.show_thread(Some("t".into()));
        harness.engine.show_thread(next);
        let later = SystemTime::now() + Duration::from_secs(3 * 60);
        lock(&harness.engine.state).close_idle_lingering(later);
        assert!(*process.closed.lock().unwrap(), "{name}");
    }

    let (harness, process) = leave_process_waiting("kept-process-answered");
    harness.engine.show_thread(Some("t".into()));
    let mut state = lock(&harness.engine.state);
    state.lingering.get_mut("t").unwrap().awaits_turn = false;
    state.close_idle_lingering(SystemTime::now() + Duration::from_secs(10));
    drop(state);
    assert!(*process.closed.lock().unwrap(), "no next turn is due in it");
}

#[test]
fn a_kept_process_that_stays_quiet_too_long_is_ended() {
    let (harness, process) = leave_dev_server_running("kept-process-quiet");
    let now = SystemTime::now();

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(60 * 60));
    assert!(!*process.closed.lock().unwrap(), "its dev server runs");

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(5 * 60 * 60));
    assert!(*process.closed.lock().unwrap());
    assert!(lock(&harness.engine.state).lingering.is_empty());
    assert!(running_in_background(&harness).is_empty());
}

#[test]
fn a_kept_process_with_nothing_running_is_ended_after_two_minutes_quiet() {
    let (harness, process) = leave_dev_server_running("kept-process-done");
    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    let now = SystemTime::now();

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(60));
    assert!(!*process.closed.lock().unwrap());

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(3 * 60));
    assert!(*process.closed.lock().unwrap());
}

#[test]
fn a_kept_process_with_a_run_ahead_may_stay_quiet_as_long_as_one_with_commands() {
    let (harness, process) = leave_dev_server_running("kept-process-wakeup");
    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    *process.awaits_work.lock().unwrap() = true;
    let now = SystemTime::now();

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(60 * 60));
    assert!(!*process.closed.lock().unwrap(), "its wakeup is ahead");

    lock(&harness.engine.state).close_idle_lingering(now + Duration::from_secs(5 * 60 * 60));
    assert!(*process.closed.lock().unwrap());
}

#[test]
fn a_next_message_starts_a_new_process_when_the_kept_one_went_quiet_too_long() {
    let (harness, process) = leave_dev_server_running("kept-process-slept");
    process.report(ProviderOutput::BackgroundTasks {
        tasks: Vec::new(),
        waiting: false,
    });
    lock(&harness.engine.state)
        .lingering
        .get_mut("t")
        .unwrap()
        .heard_at = SystemTime::now() - Duration::from_secs(24 * 60 * 60);

    harness.send("t", "m2", "good morning");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));

    assert!(*process.closed.lock().unwrap());
    assert!(process.continued.lock().unwrap().is_empty());
    assert_eq!(*process.spawned.lock().unwrap(), 2);
}

#[test]
fn what_a_kept_process_reports_counts_as_heard() {
    let (harness, process) = leave_dev_server_running("kept-process-heard");
    let heard = || lock(&harness.engine.state).lingering["t"].heard_at;
    let before = heard();
    thread::sleep(Duration::from_millis(20));

    process.report(ProviderOutput::BackgroundTasks {
        tasks: vec![dev_server()],
        waiting: true,
    });

    assert!(heard() > before);
}

#[test]
fn ending_the_agents_ends_running_turns_and_kept_processes() {
    let (harness, process) = leave_dev_server_running("kept-process-quit");
    harness.send("t", "m2", "is it up?");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    assert!(lock(&harness.engine.state).turns.contains_key("t"));

    harness.engine.end_agents();

    assert!(*process.closed.lock().unwrap());
}

#[test]
fn the_agent_awaits_its_background_commands_while_its_turn_runs() {
    let (harness, _process) = leave_dev_server_running("kept-process-await");
    let call = |harness: &Harness| {
        lock(&harness.engine.state).call_tool(
            "t",
            background::TOOL,
            &serde_json::json!({ "backgroundTaskIds": ["b1", "b9"] }),
        )
    };
    assert!(call(&harness).is_err(), "no turn runs");

    harness.send("t", "m2", "run the tests");
    harness.wait_for(|event| matches!(event, Event::TurnStarted { .. }).then_some(()));
    let answer = call(&harness).unwrap();

    assert_eq!(answer["backgroundTaskIds"], serde_json::json!(["b1"]));
    assert_eq!(answer["notRunning"], serde_json::json!(["b9"]));
    assert!(answer["next"].is_string());
}

/// Lists `live` and knows `offline` without running anything.
struct CatalogAdapter {
    provider: &'static str,
    live: Vec<&'static str>,
    offline: Option<Vec<&'static str>>,
}

fn catalog_of(provider: &str, slugs: &[&str]) -> hoshi_core::ProviderModels {
    hoshi_core::ProviderModels {
        provider: provider.into(),
        default_model: slugs.first().map(|slug| (*slug).to_owned()),
        models: slugs
            .iter()
            .map(|slug| hoshi_core::ModelInfo {
                slug: (*slug).into(),
                name: format!("Model {slug}"),
                short_name: (*slug).into(),
                legacy: false,
                secondary: false,
                is_new: false,
                update_required: false,
                efforts: Vec::new(),
                default_effort: None,
                fast_mode: false,
                ultracode: false,
            })
            .collect(),
        compacts_idle_threads: false,
    }
}

impl ProviderAdapter for CatalogAdapter {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        catalog_of(self.provider, &self.live)
    }

    fn offline_models(&self) -> Option<hoshi_core::ProviderModels> {
        self.offline
            .as_ref()
            .map(|slugs| catalog_of(self.provider, slugs))
    }

    fn compacts_idle_threads(&self) -> bool {
        self.provider == DEFAULT_PROVIDER
    }

    fn start_turn(
        &self,
        _request: TurnRequest,
        _sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        Err(TurnFailure::ProviderDisabled)
    }
}

fn catalog_adapter(
    provider: &'static str,
    live: &[&'static str],
    offline: Option<&[&'static str]>,
) -> Arc<dyn ProviderAdapter> {
    Arc::new(CatalogAdapter {
        provider,
        live: live.to_vec(),
        offline: offline.map(<[_]>::to_vec),
    })
}

fn slugs(catalog: &hoshi_core::ProviderModels) -> Vec<&str> {
    catalog
        .models
        .iter()
        .map(|model| model.slug.as_str())
        .collect()
}

fn catalog_engine(data_dir: &Path) -> Engine {
    Engine::from_store(Store::open_in_memory().unwrap(), data_dir, Arc::new(|_| {})).unwrap()
}

#[test]
fn the_models_listed_last_run_are_known_at_once_after_a_restart() {
    let data_dir = scratch_dir("known-models");
    let engine = catalog_engine(&data_dir);
    engine.set_adapters(vec![
        catalog_adapter("copilot", &["gpt-6"], None),
        catalog_adapter(DEFAULT_PROVIDER, &["claude-haiku-5-5"], None),
    ]);
    assert!(engine.known_provider_models().is_empty());
    engine.provider_models();

    let restarted = catalog_engine(&data_dir);
    restarted.set_adapters(vec![
        catalog_adapter("copilot", &[], None),
        catalog_adapter(DEFAULT_PROVIDER, &[], None),
    ]);
    let known = restarted.known_provider_models();

    let providers: Vec<_> = known
        .iter()
        .map(|catalog| catalog.provider.as_str())
        .collect();
    assert_eq!(providers, [DEFAULT_PROVIDER, "copilot"]);
    assert_eq!(slugs(&known[0]), ["claude-haiku-5-5"]);
    assert_eq!(known[0].models[0].name, "Model claude-haiku-5-5");
    assert!(known[0].compacts_idle_threads);
    assert_eq!(slugs(&known[1]), ["gpt-6"]);
    assert!(
        data_dir
            .join("caches")
            .join("providers")
            .join("copilot.json")
            .exists()
    );
}

#[test]
fn a_listing_that_comes_back_empty_keeps_the_models_known_before() {
    let data_dir = scratch_dir("known-models-empty");
    let engine = catalog_engine(&data_dir);
    engine.set_adapters(vec![catalog_adapter("copilot", &["gpt-6"], None)]);
    engine.provider_models();

    engine.set_adapters(vec![catalog_adapter("copilot", &[], None)]);
    engine.provider_models();

    assert_eq!(slugs(&engine.known_provider_models()[0]), ["gpt-6"]);
}

#[test]
fn a_disabled_provider_s_kept_models_are_left_out() {
    let data_dir = scratch_dir("known-models-disabled");
    let engine = catalog_engine(&data_dir);
    engine.set_adapters(vec![
        catalog_adapter(DEFAULT_PROVIDER, &["opus"], None),
        catalog_adapter("copilot", &["gpt-6"], None),
    ]);
    engine.provider_models();

    engine.set_adapters(vec![catalog_adapter(DEFAULT_PROVIDER, &[], None)]);
    let known = engine.known_provider_models();

    assert_eq!(known.len(), 1);
    assert_eq!(known[0].provider, DEFAULT_PROVIDER);
}

#[test]
fn the_offline_catalog_comes_first_and_kept_models_add_what_it_lacks() {
    let data_dir = scratch_dir("known-models-offline");
    let engine = catalog_engine(&data_dir);
    engine.set_adapters(vec![catalog_adapter(
        DEFAULT_PROVIDER,
        &["haiku", "opus"],
        None,
    )]);
    engine.provider_models();

    engine.set_adapters(vec![catalog_adapter(
        DEFAULT_PROVIDER,
        &[],
        Some(&["opus", "sonnet"]),
    )]);
    let known = engine.known_provider_models();

    assert_eq!(slugs(&known[0]), ["opus", "sonnet", "haiku"]);
    assert_eq!(known[0].default_model.as_deref(), Some("opus"));
}

#[test]
fn an_offline_catalog_is_known_before_any_listing() {
    let engine = catalog_engine(&scratch_dir("known-models-first-run"));
    engine.set_adapters(vec![
        catalog_adapter("copilot", &["gpt-6"], None),
        catalog_adapter(DEFAULT_PROVIDER, &["opus"], Some(&["opus"])),
    ]);

    let known = engine.known_provider_models();

    assert_eq!(known.len(), 1);
    assert_eq!(slugs(&known[0]), ["opus"]);
}

#[test]
fn a_kept_file_holding_another_provider_s_models_is_ignored() {
    let data_dir = scratch_dir("known-models-identity");
    let dir = provider_cache::dir(&data_dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("codex.json"),
        serde_json::to_string(&catalog_of("copilot", &["gpt-6"])).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join(format!("{DEFAULT_PROVIDER}.json")), "not json").unwrap();
    let engine = catalog_engine(&data_dir);
    engine.set_adapters(vec![
        catalog_adapter("codex", &[], None),
        catalog_adapter(DEFAULT_PROVIDER, &[], None),
    ]);

    assert!(engine.known_provider_models().is_empty());
}

mod agent_threads;
mod issues;
mod merged_branch;

/// A forge that holds each change until the test answers it, and makes the ones it takes.
struct HeldForge {
    detail: Mutex<PullRequestDetail>,
    asked: Mutex<Sender<PullRequestAction>>,
    answers: Mutex<Receiver<bool>>,
}

impl Forge for HeldForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Bitbucket
    }
    fn viewer(&self) -> Result<String, ForgeError> {
        Ok("ana".into())
    }
    fn pull_request_for_branch(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        Ok(None)
    }
    fn pull_request(&self, _: &RepositoryRef, _: u32) -> Result<PullRequest, ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn search_pull_requests(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        Ok(Vec::new())
    }
    fn pull_request_detail(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<PullRequestDetail, ForgeError> {
        Ok(self.detail.lock().unwrap().clone())
    }
    fn pull_request_files(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<Vec<hoshi_forge::PullRequestFile>, ForgeError> {
        Ok(Vec::new())
    }
    fn act(
        &self,
        _: &RepositoryRef,
        _: u32,
        _: &str,
        action: &PullRequestAction,
    ) -> Result<(), ForgeError> {
        self.asked.lock().unwrap().send(action.clone()).unwrap();
        let answer = self
            .answers
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
        if answer != Ok(true) {
            return Err(ForgeError::Rejected("refused".into()));
        }
        let mut detail = self.detail.lock().unwrap();
        detail.expect(action, Some("ana"), "2026-11-09T12:30:00Z");
        for (index, comment) in detail
            .review_threads
            .iter_mut()
            .flat_map(|thread| &mut thread.comments)
            .enumerate()
        {
            if comment.id.is_empty() {
                comment.id = format!("new{index}");
            }
        }
        Ok(())
    }
    fn create_pull_request(
        &self,
        _: &RepositoryRef,
        _: &hoshi_forge::NewPullRequest,
    ) -> Result<PullRequest, ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn reviewer_candidates(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<hoshi_core::ReviewerCandidate>, ForgeError> {
        Ok(Vec::new())
    }
    fn labels(&self, _: &RepositoryRef) -> Result<Vec<PullRequestLabel>, ForgeError> {
        Ok(Vec::new())
    }
    fn repository(&self, _: &RepositoryRef) -> Result<RemoteRepository, ForgeError> {
        Err(ForgeError::NotFound)
    }
}

#[test]
fn a_change_shows_before_the_forge_answers_reaches_it_in_order_and_a_refusal_undoes_it() {
    let harness = Harness::in_memory("pr-act", completed_turn());
    let (asked_sender, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let forge = Arc::new(HeldForge {
        detail: Mutex::new(PullRequestDetail {
            supports: hoshi_core::PullRequestSupport::github(),
            forge_id: "12".into(),
            repository: "acme/shop".into(),
            mergeability: hoshi_core::Mergeability::Mergeable,
            merge_methods: Vec::new(),
            can_edit: true,
            body: String::new(),
            changed_files: 1,
            reviewers: Vec::new(),
            voters: Vec::new(),
            labels: Vec::new(),
            checks: Vec::new(),
            review_threads: vec![hoshi_core::ReviewThread {
                id: "r1".into(),
                path: None,
                line: None,
                side: hoshi_core::DiffSide::New,
                resolved: false,
                comments: vec![hoshi_core::ReviewComment {
                    id: "c1".into(),
                    author: Some("bo".into()),
                    body: "Rename this".into(),
                    created_at: "2026-11-09T12:00:00Z".into(),
                    url: String::new(),
                    source: String::new(),
                    mentions: Vec::new(),
                }],
            }],
            tasks: Vec::new(),
            pending_comments: Vec::new(),
            merge_blockers: Vec::new(),
            timeline: Vec::new(),
        }),
        asked: Mutex::new(asked_sender),
        answers: Mutex::new(answers),
    });
    harness.engine.set_forges(vec![forge.clone()]);
    {
        let mut state = lock(&harness.engine.state);
        state.repositories.insert(
            "p".into(),
            RepositoryRef {
                forge: ForgeKind::Bitbucket,
                host: "bitbucket.org".into(),
                owner: "Acme".into(),
                name: "Shop".into(),
            },
        );
        state.viewers.insert(ForgeKind::Bitbucket, "ana".into());
        state.pull_requests.record(
            "t",
            ForgeKind::Bitbucket,
            Ok(Some(FakeBitbucket::pull_request(
                &hoshi_forge::NewPullRequest {
                    head: "fix/login".into(),
                    base: "main".into(),
                    title: "Fix the login".into(),
                    body: String::new(),
                    draft: false,
                },
            ))),
            false,
            Instant::now(),
            chrono::Utc::now(),
        );
    }
    let engine = &harness.engine;
    let shown = |what: &str, check: &dyn Fn(&PullRequestDetail) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if engine
                .pull_request_detail("t")
                .is_some_and(|detail| check(&detail))
            {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let resolved = |detail: &PullRequestDetail| detail.review_threads[0].resolved;
    shown("the first read", &|detail| !resolved(detail));
    let resolve = |resolved| PullRequestAction::SetThreadResolved {
        thread_id: "r1".into(),
        resolved,
    };
    let reply = PullRequestAction::ReplyToThread {
        thread_id: "r1".into(),
        body: "Renamed".into(),
    };
    let wait = Duration::from_secs(10);

    std::thread::scope(|scope| {
        let url = "https://bitbucket.org/acme/shop/pull-requests/12";
        assert!(
            engine
                .run_pull_request_action(
                    "t",
                    "https://bitbucket.org/acme/shop/pull-requests/11",
                    "11",
                    &resolve(true)
                )
                .is_err()
        );
        let first = scope.spawn(|| engine.run_pull_request_action("t", url, "12", &resolve(true)));
        assert_eq!(asked.recv_timeout(wait).unwrap(), resolve(true));
        shown("a switch shows before the forge answers", &resolved);
        let second =
            scope.spawn(|| engine.run_pull_request_action("t", url, "12", &resolve(false)));
        shown("the later ask shows over the earlier", &|detail| {
            !resolved(detail)
        });
        assert!(
            asked.recv_timeout(Duration::from_millis(200)).is_err(),
            "the next change waits for the one before"
        );
        answer.send(true).unwrap();
        assert_eq!(asked.recv_timeout(wait).unwrap(), resolve(false));
        answer.send(false).unwrap();
        assert!(first.join().unwrap().is_ok());
        assert!(second.join().unwrap().is_err());
        shown("a refused change stops showing", &resolved);

        let third = scope.spawn(|| engine.run_pull_request_action("t", url, "12", &reply));
        assert_eq!(asked.recv_timeout(wait).unwrap(), reply);
        let replies = |detail: &PullRequestDetail| detail.review_threads[0].comments.len();
        assert_eq!(
            engine
                .pull_request_detail("t")
                .map(|detail| replies(&detail)),
            Some(1),
            "typed text shows once the forge took it"
        );
        answer.send(true).unwrap();
        assert!(third.join().unwrap().is_ok());
        shown("the reply shows once taken", &|detail| replies(detail) == 2);
    });
    shown("the forge's read agrees", &|detail| {
        resolved(detail) && detail.review_threads[0].comments.len() == 2
    });
}

/// Thread `t`'s agent process, kept after each turn, with suggestions on.
fn suggesting(name: &str) -> (Harness, Arc<KeptProcess>) {
    let harness = Harness::in_memory(name, Vec::new());
    let process = Arc::new(KeptProcess {
        takes_turns: Mutex::new(true),
        lingers: Mutex::new(true),
        ..KeptProcess::default()
    });
    harness
        .engine
        .set_adapter(Some(Arc::new(KeptAdapter(process.clone()))));
    harness.engine.set_suggest_next_prompt(true);
    (harness, process)
}

fn suggest(process: &KeptProcess, text: &str) {
    process.report(ProviderOutput::PromptSuggestion { text: text.into() });
}

fn complete(harness: &Harness, process: &KeptProcess) {
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Completed,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Completed);
}

fn told(harness: &Harness) -> Vec<Option<String>> {
    harness
        .suggestions
        .try_iter()
        .map(|update| {
            assert_eq!(update.thread_id, "t");
            update.text
        })
        .collect()
}

#[test]
fn a_suggestion_is_offered_after_the_users_turn_until_the_next_one_starts() {
    let (harness, process) = suggesting("suggest");
    harness.send("t", "m1", "fix the cart");
    suggest(&process, "too early");
    assert_eq!(told(&harness), []);

    complete(&harness, &process);
    suggest(&process, "now add tests");
    assert_eq!(told(&harness), [Some("now add tests".into())]);

    harness.send("t", "m2", "now add tests");
    assert_eq!(told(&harness), [None]);
    assert_eq!(
        *process.suggesting.lock().unwrap(),
        [PromptSuggestions::AfterTurn; 2]
    );
}

#[test]
fn turns_the_user_did_not_write_and_compactions_suggest_nothing() {
    let (harness, process) = suggesting("suggest-others");
    harness
        .engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "m1".into(),
            text: "count the files".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Agent,
        })
        .unwrap();
    complete(&harness, &process);
    suggest(&process, "now the folders");

    harness.send("t", "m2", "/compact");
    complete(&harness, &process);
    suggest(&process, "go on");

    assert_eq!(told(&harness), []);
    assert_eq!(
        *process.suggesting.lock().unwrap(),
        [PromptSuggestions::NotNow; 2]
    );
}

#[test]
fn turning_suggestions_off_withdraws_the_one_offered_and_asks_for_no_more() {
    let (harness, process) = suggesting("suggest-off");
    harness.send("t", "m1", "fix the cart");
    complete(&harness, &process);
    suggest(&process, "now add tests");

    harness.engine.set_suggest_next_prompt(false);
    suggest(&process, "and commit it");
    assert_eq!(told(&harness), [Some("now add tests".into()), None]);

    harness.send("t", "m2", "commit it");
    assert_eq!(
        process.suggesting.lock().unwrap().last(),
        Some(&PromptSuggestions::Off)
    );
}

#[test]
fn a_turn_that_did_not_complete_suggests_nothing() {
    let (harness, process) = suggesting("suggest-interrupted");
    harness.send("t", "m1", "fix the cart");
    process.report(ProviderOutput::TurnCompleted {
        outcome: TurnOutcome::Interrupted,
    });
    assert_eq!(harness.wait_for_turn_end(), TurnOutcome::Interrupted);

    assert!(
        lock(&harness.engine.state).lingering.contains_key("t"),
        "its process stays"
    );
    suggest(&process, "now add tests");
    assert_eq!(told(&harness), []);
}

#[test]
fn a_late_suggestion_is_dropped_once_the_next_turn_waits_to_start() {
    let (harness, process) = suggesting("suggest-parked");
    harness.send("t", "m1", "fix the cart");
    complete(&harness, &process);
    assert!(lock(&harness.engine.state).begin_update(DEFAULT_PROVIDER));

    harness.send("t", "m2", "now add tests");
    suggest(&process, "now add tests");
    stop(&harness);
    suggest(&process, "and commit it");

    assert_eq!(told(&harness), []);
}

#[test]
fn a_suggestion_is_no_sign_of_life_of_its_process() {
    let (harness, process) = suggesting("suggest-heard");
    harness.send("t", "m1", "fix the cart");
    complete(&harness, &process);
    let heard = || lock(&harness.engine.state).lingering["t"].heard_at;
    let before = heard();
    thread::sleep(Duration::from_millis(20));

    suggest(&process, "now add tests");

    assert_eq!(told(&harness), [Some("now add tests".into())]);
    assert_eq!(heard(), before);
}

#[test]
fn a_suggestion_goes_with_its_thread_its_project_and_a_rewind() {
    let gone_after = |name: &str, command: Command| {
        let (harness, process) = suggesting(name);
        harness.send("t", "m1", "fix the cart");
        complete(&harness, &process);
        suggest(&process, "now add tests");

        harness.engine.dispatch(command).unwrap();

        assert_eq!(
            told(&harness),
            [Some("now add tests".into()), None],
            "{name}"
        );
        assert!(lock(&harness.engine.state).suggested.is_empty(), "{name}");
    };
    gone_after(
        "suggest-deleted",
        Command::ThreadDelete {
            thread_id: "t".into(),
        },
    );
    gone_after(
        "suggest-project",
        Command::ProjectRemove {
            project_id: "p".into(),
        },
    );
    gone_after(
        "suggest-rewound",
        Command::ThreadRewind {
            thread_id: "t".into(),
            message_id: "m1".into(),
            rewind: hoshi_core::Rewind::Start,
        },
    );
}
