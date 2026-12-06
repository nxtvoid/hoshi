use super::*;
use hoshi_core::ProviderSignInFailure;
use hoshi_providers::PendingSignIn;

/// A sign-in that ends when the test says, or once cancelled.
struct ScriptedSignIn {
    url: String,
    asks_for_code: bool,
    codes: Arc<Mutex<Vec<String>>>,
    finish: Mutex<Receiver<Result<(), ProviderSignInFailure>>>,
    cancelled: Arc<AtomicBool>,
    alive: Arc<AtomicUsize>,
}

impl PendingSignIn for ScriptedSignIn {
    fn url(&self) -> &str {
        &self.url
    }

    fn asks_for_code(&self) -> bool {
        self.asks_for_code
    }

    fn submit(&self, response: &str) -> Result<(), ProviderSignInFailure> {
        self.codes.lock().unwrap().push(response.to_owned());
        Ok(())
    }

    fn wait(&self, cancel: &AtomicBool) -> Result<(), ProviderSignInFailure> {
        let finish = self.finish.lock().unwrap();
        loop {
            if cancel.load(Ordering::SeqCst) {
                self.cancelled.store(true, Ordering::SeqCst);
                return Err(ProviderSignInFailure::Cancelled);
            }
            match finish.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ProviderSignInFailure::Ended);
                }
            }
        }
    }
}

impl Drop for ScriptedSignIn {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Signs in on a page the test finishes; its start waits for `gate` when one is set.
#[derive(Default)]
struct SigningAdapter {
    asks_for_code: bool,
    gate: Mutex<Option<Receiver<()>>>,
    finish: Mutex<Option<Sender<Result<(), ProviderSignInFailure>>>>,
    codes: Arc<Mutex<Vec<String>>>,
    cancelled: Arc<AtomicBool>,
    alive: Arc<AtomicUsize>,
    started: AtomicUsize,
    signed_out: AtomicUsize,
}

impl SigningAdapter {
    fn finish(&self, result: Result<(), ProviderSignInFailure>) {
        let finish = self.finish.lock().unwrap().take().unwrap();
        finish.send(result).unwrap();
    }
}

impl ProviderAdapter for SigningAdapter {
    fn provider(&self) -> &'static str {
        DEFAULT_PROVIDER
    }

    fn models(&self) -> hoshi_core::ProviderModels {
        hoshi_core::ProviderModels::default()
    }

    fn start_sign_in(&self) -> Result<Box<dyn PendingSignIn>, ProviderSignInFailure> {
        self.started.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = self.gate.lock().unwrap().take() {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        let (sender, finish) = mpsc::channel();
        *self.finish.lock().unwrap() = Some(sender);
        self.alive.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ScriptedSignIn {
            url: "https://example.com/sign-in".into(),
            asks_for_code: self.asks_for_code,
            codes: self.codes.clone(),
            finish: Mutex::new(finish),
            cancelled: self.cancelled.clone(),
            alive: self.alive.clone(),
        }))
    }

    fn sign_out(&self) -> Result<(), ProviderSignInFailure> {
        self.signed_out.fetch_add(1, Ordering::SeqCst);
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

fn engine_with(name: &str, adapter: &Arc<SigningAdapter>) -> Engine {
    let engine = Engine::from_store(
        Store::open_in_memory().unwrap(),
        &scratch_dir(name),
        Arc::new(|_| {}),
    )
    .unwrap();
    engine.set_adapter(Some(adapter.clone()));
    engine
}

fn sign_in_of(engine: &Engine) -> Option<ProviderSignIn> {
    engine
        .providers_status()
        .sign_ins
        .get(DEFAULT_PROVIDER)
        .cloned()
}

#[test]
fn a_sign_in_waits_for_its_page_and_takes_the_code_it_shows() {
    let adapter = Arc::new(SigningAdapter {
        asks_for_code: true,
        ..SigningAdapter::default()
    });
    let engine = engine_with("sign-in-code", &adapter);

    let url = engine.sign_in(DEFAULT_PROVIDER).unwrap();
    assert_eq!(url, "https://example.com/sign-in");
    assert_eq!(
        sign_in_of(&engine),
        Some(ProviderSignIn::Waiting {
            url,
            asks_for_code: true,
            attempt: 1,
        })
    );
    assert_eq!(
        engine.submit_sign_in_code(DEFAULT_PROVIDER, 0, "4/0-stale"),
        Err(ProviderSignInFailure::Ended),
        "a code for an earlier sign-in never reaches this one"
    );
    engine
        .submit_sign_in_code(DEFAULT_PROVIDER, 1, "4/0-code")
        .unwrap();
    assert_eq!(*adapter.codes.lock().unwrap(), ["4/0-code"]);

    adapter.finish(Ok(()));
    wait_until(|| sign_in_of(&engine) == Some(ProviderSignIn::Succeeded));
    assert_eq!(
        engine
            .providers_status()
            .accounts
            .get(DEFAULT_PROVIDER)
            .copied(),
        Some(ProviderAccountStatus::Ready)
    );
    assert_eq!(
        engine.submit_sign_in_code(DEFAULT_PROVIDER, 1, "again"),
        Err(ProviderSignInFailure::Ended),
        "no sign-in waits any more"
    );
}

#[test]
fn a_sign_in_that_fails_says_why() {
    let adapter = Arc::new(SigningAdapter::default());
    let engine = engine_with("sign-in-fails", &adapter);
    engine.sign_in(DEFAULT_PROVIDER).unwrap();

    adapter.finish(Err(ProviderSignInFailure::TimedOut));
    wait_until(|| {
        sign_in_of(&engine)
            == Some(ProviderSignIn::Failed {
                reason: ProviderSignInFailure::TimedOut,
            })
    });
}

#[test]
fn a_sign_in_cancelled_while_it_starts_is_let_go_once_ready() {
    let (release, gate) = mpsc::channel();
    let adapter = Arc::new(SigningAdapter {
        gate: Mutex::new(Some(gate)),
        ..SigningAdapter::default()
    });
    let engine = Arc::new(engine_with("sign-in-cancel-starting", &adapter));
    let starting = {
        let engine = engine.clone();
        thread::spawn(move || engine.sign_in(DEFAULT_PROVIDER))
    };
    wait_until(|| adapter.started.load(Ordering::SeqCst) == 1);
    assert_eq!(sign_in_of(&engine), Some(ProviderSignIn::Starting));

    engine.cancel_sign_in(DEFAULT_PROVIDER);
    assert_eq!(sign_in_of(&engine), Some(ProviderSignIn::Idle));
    release.send(()).unwrap();

    assert_eq!(
        starting.join().unwrap(),
        Err(ProviderSignInFailure::Cancelled)
    );
    assert_eq!(adapter.alive.load(Ordering::SeqCst), 0, "its process ends");
    assert_eq!(sign_in_of(&engine), Some(ProviderSignIn::Idle));
}

#[test]
fn another_adapter_ends_the_sign_in_of_the_one_before() {
    let adapter = Arc::new(SigningAdapter::default());
    let engine = engine_with("sign-in-adapter-change", &adapter);
    engine.sign_in(DEFAULT_PROVIDER).unwrap();

    engine.set_adapter(Some(adapter.clone()));
    thread::sleep(Duration::from_millis(100));
    assert!(
        !adapter.cancelled.load(Ordering::SeqCst),
        "the same adapter keeps it"
    );

    engine.set_adapter(Some(Arc::new(SigningAdapter::default())));
    wait_until(|| adapter.cancelled.load(Ordering::SeqCst));
    assert_eq!(sign_in_of(&engine), Some(ProviderSignIn::Idle));

    engine.sign_in(DEFAULT_PROVIDER).unwrap();
    engine.set_adapter(None);
    assert_eq!(sign_in_of(&engine), None, "a provider turned off has none");
}

#[test]
fn signing_out_ends_the_sign_in_that_waits() {
    let adapter = Arc::new(SigningAdapter::default());
    let engine = engine_with("sign-in-sign-out", &adapter);
    engine.sign_in(DEFAULT_PROVIDER).unwrap();

    engine.sign_out(DEFAULT_PROVIDER).unwrap();

    assert_eq!(adapter.signed_out.load(Ordering::SeqCst), 1);
    wait_until(|| adapter.cancelled.load(Ordering::SeqCst));
    assert_eq!(sign_in_of(&engine), Some(ProviderSignIn::Idle));
    assert_eq!(
        engine
            .providers_status()
            .accounts
            .get(DEFAULT_PROVIDER)
            .copied(),
        Some(ProviderAccountStatus::SignedOut)
    );
}

#[test]
fn a_provider_without_an_adapter_cant_sign_in() {
    let engine = Engine::from_store(
        Store::open_in_memory().unwrap(),
        &scratch_dir("sign-in-no-adapter"),
        Arc::new(|_| {}),
    )
    .unwrap();
    assert_eq!(
        engine.sign_in("codex"),
        Err(ProviderSignInFailure::NotInstalled)
    );
    assert_eq!(
        engine.sign_out("codex"),
        Err(ProviderSignInFailure::NotInstalled)
    );
}
