use crate::*;

impl Engine {
    /// Checks the provider's CLI again when the last check is a few minutes old, as when
    /// the window gets focus.
    pub fn refresh_provider_version(&self) {
        let stale = lock(&self.state)
            .provider_version_checked_at
            .is_none_or(|at| at.elapsed() >= PROVIDER_VERSION_FRESH_FOR);
        if stale {
            self.check_provider_version();
        }
    }

    /// Also reads the plan's limits in the background, so they are ready when asked for.
    /// Also reads the plan's limits and checks the CLI against its releases in the background.
    pub fn set_adapter(&self, adapter: Option<Arc<dyn ProviderAdapter>>) {
        self.set_adapters(adapter.into_iter().collect());
    }

    /// The enabled providers' adapters, one per provider. Each that reports them also reads
    /// its plan's limits in the background, and the CLIs are checked against their releases.
    pub fn set_adapters(&self, adapters: Vec<Arc<dyn ProviderAdapter>>) {
        let adapter = adapters
            .iter()
            .find(|adapter| adapter.provider() == DEFAULT_PROVIDER)
            .cloned();
        let enabled = adapter.is_some();
        let any_enabled = !adapters.is_empty();
        let reporting: Vec<String> = adapters
            .iter()
            .filter(|adapter| adapter.reports_usage_limits())
            .map(|adapter| adapter.provider().to_owned())
            .collect();
        {
            let mut state = lock(&self.state);
            let replaced: Vec<(String, bool)> = state
                .adapters
                .iter()
                .filter_map(|current| {
                    let next = adapters
                        .iter()
                        .find(|next| next.provider() == current.provider());
                    match next {
                        Some(next) if Arc::ptr_eq(next, current) => None,
                        next => Some((current.provider().to_owned(), next.is_some())),
                    }
                })
                .collect();
            for (provider, kept) in replaced {
                if state.end_sign_in(&provider) && kept {
                    state.set_sign_in(&provider, ProviderSignIn::Idle);
                }
                if !kept {
                    state.provider_sign_ins.remove(&provider);
                }
            }
            let mut gone: Vec<String> = state
                .adapters
                .iter()
                .map(|adapter| adapter.provider().to_owned())
                .filter(|provider| !adapters.iter().any(|kept| kept.provider() == provider))
                .collect();
            if !enabled && !gone.iter().any(|provider| provider == DEFAULT_PROVIDER) {
                gone.push(DEFAULT_PROVIDER.to_owned());
            }
            state.adapter = adapter;
            state.adapters = adapters;
            state.usage_failed_at.clear();
            state.close_waiting_lingering(None);
            for provider in gone {
                state.forget_provider(provider);
            }
        }
        self.slash_commands.clear();
        for provider in reporting {
            let state = Arc::downgrade(&self.state);
            let probes = self.usage_probes.clone();
            thread::spawn(move || {
                if let Some(state) = state.upgrade() {
                    check_usage_limits(&state, &probes, &provider, false);
                }
            });
        }
        if any_enabled {
            let state = Arc::downgrade(&self.state);
            let maintenance = self.maintenance.clone();
            thread::spawn(move || {
                if let Some(state) = state.upgrade() {
                    check_provider_versions(&state, &maintenance, None);
                }
            });
        }
    }

    /// The default provider's CLI as last checked, without checking it.
    pub fn provider_version(&self) -> Option<ProviderVersion> {
        self.provider_version_of(DEFAULT_PROVIDER)
    }

    /// Provider `provider`'s CLI as last checked, without checking it.
    pub fn provider_version_of(&self, provider: &str) -> Option<ProviderVersion> {
        lock(&self.state).provider_versions.get(provider).cloned()
    }

    /// Checks the default provider's CLI against its latest release. While an update or
    /// another check runs, answers with what is known.
    pub fn check_provider_version(&self) -> Option<ProviderVersion> {
        check_provider_versions(&self.state, &self.maintenance, Some(DEFAULT_PROVIDER));
        self.provider_version()
    }

    /// Whether the default provider's CLI is installed and signed in. Runs the CLI.
    pub fn provider_account_status(&self) -> ProviderAccountStatus {
        let adapter = lock(&self.state).adapter.clone();
        adapter.map_or(ProviderAccountStatus::Unknown, |adapter| {
            adapter.account_status()
        })
    }

    /// Every enabled provider's CLI and account as last checked, without checking them.
    pub fn providers_status(&self) -> ProvidersStatus {
        lock(&self.state).providers_status()
    }

    /// Checks every enabled provider's CLI against its latest release, and whether it is
    /// installed and signed in. Runs each CLI, so it can take a few seconds.
    pub fn check_providers(&self) -> ProvidersStatus {
        let (adapters, checks) = {
            let mut state = lock(&self.state);
            let adapters = state.settled_adapters();
            let checks: HashMap<&str, u64> = adapters
                .iter()
                .map(|adapter| adapter.provider())
                .map(|provider| (provider, state.next_account_check(provider)))
                .collect();
            (adapters, checks)
        };
        let accounts: Vec<(
            &Arc<dyn ProviderAdapter>,
            ProviderAccountStatus,
            Option<String>,
        )> = thread::scope(|scope| {
            let accounts: Vec<_> = adapters
                .iter()
                .map(|adapter| {
                    scope.spawn(move || {
                        let status = adapter.account_status();
                        (adapter, status, adapter.signed_in_as())
                    })
                })
                .collect();
            check_provider_versions(&self.state, &self.maintenance, None);
            accounts
                .into_iter()
                .filter_map(|account| account.join().ok())
                .collect()
        });
        let codex = lock(&self.state).codex.clone();
        let codex_home = codex.as_ref().map(|codex| codex.home.clone());
        let codex_account = codex.and_then(|codex| codex_account(codex.home.as_deref()));
        let mut state = lock(&self.state);
        if state.account_checks.get(CODEX) == checks.get(CODEX)
            && state.codex.as_ref().map(|codex| codex.home.clone()) == codex_home
        {
            state.codex_account = codex_account;
        }
        for (adapter, account, login) in accounts {
            let provider = adapter.provider();
            if !state.is_current_adapter(adapter)
                || state.updating.contains(provider)
                || state.account_checks.get(provider) != checks.get(provider)
            {
                continue;
            }
            match login {
                Some(login) => state.provider_logins.insert(provider.to_owned(), login),
                None => state.provider_logins.remove(provider),
            };
            state.provider_accounts.insert(provider.to_owned(), account);
        }
        state.providers_checked_at = Some(now());
        state.providers_status()
    }

    /// Where Codex is found and keeps its sign-in; `None` while it isn't enabled.
    pub fn set_codex(&self, setup: Option<CodexSetup>) {
        let mut state = lock(&self.state);
        if setup.is_none() {
            state.codex_account = None;
        }
        state.codex = setup;
    }

    /// The adapter of `provider`, when it is enabled.
    pub fn adapter_of(&self, provider: &str) -> Option<Arc<dyn ProviderAdapter>> {
        lock(&self.state).adapter_for(provider)
    }

    /// Starts signing `provider` in and returns the page the user signs in on, for their
    /// browser; empty when it was signed in already. The sign-in then waits in the background,
    /// for [`Engine::submit_sign_in_code`] when the page shows a code; how it ends arrives as
    /// `Notification::Providers`. Runs the CLI.
    pub fn sign_in(&self, provider: &str) -> Result<String, ProviderSignInFailure> {
        let (adapter, started, codex) = {
            let mut state = lock(&self.state);
            let adapter = state
                .adapter_for(provider)
                .ok_or(ProviderSignInFailure::NotInstalled)?;
            state.end_sign_in(provider);
            state.set_sign_in(provider, ProviderSignIn::Starting);
            let codex = state.codex.clone().filter(|_| provider == CODEX);
            (adapter, state.sign_in_generation(provider), codex)
        };
        let started_sign_in = adapter.start_sign_in();
        let mut state = lock(&self.state);
        let current = state.sign_in_generation(provider) == started
            && state
                .adapter_for(provider)
                .is_some_and(|current| Arc::ptr_eq(&current, &adapter));
        let sign_in: Arc<dyn PendingSignIn> = match (started_sign_in, current) {
            (Ok(sign_in), true) => Arc::from(sign_in),
            (Ok(sign_in), false) => {
                drop(state);
                drop(sign_in);
                return Err(ProviderSignInFailure::Cancelled);
            }
            (Err(reason), current) => {
                if current {
                    state.set_sign_in(
                        provider,
                        ProviderSignIn::Failed {
                            reason: reason.clone(),
                        },
                    );
                }
                return Err(reason);
            }
        };
        let url = sign_in.url().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        state.waiting_sign_ins.insert(
            provider.to_owned(),
            WaitingSignIn {
                sign_in: sign_in.clone(),
                cancel: cancel.clone(),
            },
        );
        if !url.is_empty() {
            state.set_sign_in(
                provider,
                ProviderSignIn::Waiting {
                    url: url.clone(),
                    asks_for_code: sign_in.asks_for_code(),
                    attempt: started,
                },
            );
        }
        drop(state);
        let state = Arc::downgrade(&self.state);
        let provider = provider.to_owned();
        thread::spawn(move || {
            let result = sign_in.wait(&cancel);
            let Some(state) = state.upgrade() else {
                return;
            };
            if result.is_ok() {
                adapter.forget_version();
                adapter.invalidate_models();
                lock(&state).forget_models(&provider);
            }
            let account = codex.map(|codex| codex_account(codex.home.as_deref()));
            let mut state = lock(&state);
            let current = state
                .waiting_sign_ins
                .get(&provider)
                .is_some_and(|waiting| Arc::ptr_eq(&waiting.cancel, &cancel));
            if !current {
                return;
            }
            state.waiting_sign_ins.remove(&provider);
            match result {
                Ok(()) => {
                    state.usage_failed_at.remove(&provider);
                    if let Some(account) = account {
                        state.codex_account = account;
                    }
                    if state.adapter_for(&provider).is_some() {
                        state.next_account_check(&provider);
                        state
                            .provider_accounts
                            .insert(provider.clone(), ProviderAccountStatus::Ready);
                    }
                    state.set_sign_in(&provider, ProviderSignIn::Succeeded);
                    state.close_waiting_lingering(Some(&provider));
                }
                Err(reason) => state.set_sign_in(&provider, ProviderSignIn::Failed { reason }),
            }
        });
        Ok(url)
    }

    /// Hands `provider`'s sign-in `attempt`, as `ProviderSignIn::Waiting` names it, what the
    /// user pasted: the code its page showed, or the address the browser ended on. Fails when
    /// the sign-in takes neither, or when that one no longer waits.
    pub fn submit_sign_in_code(
        &self,
        provider: &str,
        attempt: u64,
        code: &str,
    ) -> Result<(), ProviderSignInFailure> {
        let sign_in = {
            let state = lock(&self.state);
            state
                .waiting_sign_ins
                .get(provider)
                .filter(|_| state.sign_in_generation(provider) == attempt)
                .map(|waiting| waiting.sign_in.clone())
        };
        sign_in.ok_or(ProviderSignInFailure::Ended)?.submit(code)
    }

    /// Stops `provider`'s sign-in that waits for the user, or that is still starting.
    pub fn cancel_sign_in(&self, provider: &str) {
        let mut state = lock(&self.state);
        if state.end_sign_in(provider) {
            state.set_sign_in(provider, ProviderSignIn::Idle);
        }
    }

    /// Signs `provider` out through its CLI, ending a sign-in that goes on. Runs the CLI.
    pub fn sign_out(&self, provider: &str) -> Result<(), ProviderSignInFailure> {
        let adapter = {
            let mut state = lock(&self.state);
            let adapter = state
                .adapter_for(provider)
                .ok_or(ProviderSignInFailure::NotInstalled)?;
            if state.end_sign_in(provider) {
                state.set_sign_in(provider, ProviderSignIn::Idle);
            }
            adapter
        };
        adapter.sign_out()?;
        adapter.forget_version();
        adapter.invalidate_models();
        let mut state = lock(&self.state);
        state.forget_models(provider);
        let current = state
            .adapter_for(provider)
            .is_some_and(|current| Arc::ptr_eq(&current, &adapter));
        if !current {
            drop(state);
            self.check_provider_account(provider);
            return Ok(());
        }
        if provider == CODEX {
            state.codex_account = None;
        }
        state.next_account_check(provider);
        state
            .provider_accounts
            .insert(provider.to_owned(), ProviderAccountStatus::SignedOut);
        state.set_sign_in(provider, ProviderSignIn::Idle);
        state.close_waiting_lingering(Some(provider));
        Ok(())
    }

    /// Lets go of the models last listed for `provider`, as when its settings name another
    /// account.
    pub fn forget_models(&self, provider: &str) {
        lock(&self.state).forget_models(provider);
    }

    /// Keeps `key` as the API key Antigravity signs in with, or forgets the saved one for
    /// `None`, and checks the account again.
    pub fn set_antigravity_api_key(&self, key: Option<&str>) -> Result<(), String> {
        match key.map(str::trim).filter(|key| !key.is_empty()) {
            Some(key) => secrets::write(SecretKey::AntigravityApiKey, key)?,
            None => secrets::delete(SecretKey::AntigravityApiKey)?,
        }
        if let Some(adapter) = self.adapter_of(ANTIGRAVITY) {
            adapter.invalidate_models();
        }
        self.forget_models(ANTIGRAVITY);
        {
            let mut state = lock(&self.state);
            state.usage_failed_at.remove(ANTIGRAVITY);
            state.close_waiting_lingering(Some(ANTIGRAVITY));
        }
        self.check_provider_account(ANTIGRAVITY);
        Ok(())
    }

    /// Whether an Antigravity API key is saved. Reads the system's credential store.
    pub fn antigravity_api_key_saved(&self) -> bool {
        crate::antigravity_api_key().is_some_and(|key| !key.trim().is_empty())
    }

    /// Checks again, in the background, whether `provider` is installed and signed in, as
    /// after its sign-in settings changed. Only the latest check counts; one asked for while
    /// the provider's CLI is updated runs once the update ends.
    pub fn check_provider_account(&self, provider: &str) {
        check_provider_account(&self.state, provider);
    }

    /// Updates the default provider's CLI in the background; its progress arrives as
    /// `Notification::ProviderVersion`.
    pub fn update_provider(&self) {
        self.update_provider_of(DEFAULT_PROVIDER);
    }

    /// Updates provider `provider`'s CLI in the background; its progress arrives as
    /// `Notification::ProviderVersion`.
    pub fn update_provider_of(&self, provider: &str) {
        self.keep_provider(provider, Upkeep::Update);
    }

    /// Installs hoshi's copy of provider `provider`'s CLI again to repair it, or over the
    /// user's own, in the background.
    pub fn reinstall_provider_of(&self, provider: &str) {
        self.keep_provider(provider, Upkeep::Reinstall);
    }

    /// Removes hoshi's copy of provider `provider`'s CLI in the background; the user's own,
    /// if any, runs from then on.
    pub fn remove_provider_copy_of(&self, provider: &str) {
        self.keep_provider(provider, Upkeep::Remove);
    }

    /// Stops the download of an install hoshi runs itself, which then fails as cancelled.
    pub fn cancel_provider_update_of(&self, provider: &str) {
        if let Some(options) = lock(&self.state).update_options.get(provider) {
            options
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn keep_provider(&self, provider: &str, upkeep: Upkeep) {
        if !lock(&self.state).begin_update(provider) {
            return;
        }
        let state = Arc::downgrade(&self.state);
        let maintenance = self.maintenance.clone();
        let provider = provider.to_owned();
        thread::spawn(move || {
            if let Some(state) = state.upgrade() {
                keep_provider(&state, &maintenance, &provider, upkeep);
            }
        });
    }

    /// What a prompt can start with in the thread's folder, or in the chats folder for a
    /// chat not created yet. `None` while no provider is enabled or when it can't say. Can
    /// run the provider's CLI.
    pub fn slash_commands(
        &self,
        project_id: Option<&str>,
        thread_id: Option<&str>,
    ) -> Result<Option<Vec<SlashCommand>>, CommandError> {
        let cwd = match self.composer_cwd(project_id, thread_id)? {
            Some(cwd) => cwd,
            None => {
                let chats_dir = lock(&self.state).chats_dir.clone();
                std::fs::create_dir_all(&chats_dir).map_err(|error| CommandError::Internal {
                    detail: error.to_string(),
                })?;
                chats_dir.to_string_lossy().into_owned()
            }
        };
        let adapter = {
            let state = lock(&self.state);
            let provider = thread_id
                .and_then(|thread_id| state.model.thread(thread_id))
                .map_or(DEFAULT_PROVIDER, |thread| thread.provider.as_str());
            state
                .adapter_for(provider)
                .filter(|_| !state.updating.contains(provider))
        };
        let Some(adapter) = adapter else {
            return Ok(None);
        };
        let root = PathBuf::from(&cwd);
        let key = format!("{}\n{cwd}", adapter.provider());
        let commands = self
            .slash_commands
            .get(&key, move || adapter.slash_commands(&root));
        Ok(commands.map(|commands| commands.as_ref().clone()))
    }

    pub fn refresh_model_picker(&self, picker: bool) {
        let adapters = lock(&self.state).settled_adapters();
        for adapter in adapters {
            adapter.refresh_catalog(picker);
        }
    }

    pub fn live_catalogs(&self) -> Vec<ProviderModels> {
        let adapters = lock(&self.state).adapters.clone();
        adapters
            .into_iter()
            .filter_map(|adapter| {
                let mut catalog = adapter.live_catalog()?;
                catalog.compacts_idle_threads = adapter.compacts_idle_threads();
                Some(catalog)
            })
            .collect()
    }

    /// The default provider's models. Can run the provider's CLI.
    pub fn models(&self) -> Option<ProviderModels> {
        let adapter = lock(&self.state).adapter.clone()?;
        Some(adapter.models())
    }

    /// Every enabled provider's models, the default provider first. Runs the providers' CLIs
    /// side by side, and keeps what they list for [`Engine::known_provider_models`]. One that
    /// lists none though it isn't signed out, or whose account changed meanwhile, answers with
    /// what was last kept.
    pub fn provider_models(&self) -> Vec<ProviderModels> {
        let (adapters, updating, generations) = {
            let state = lock(&self.state);
            (
                state.settled_adapters(),
                state.updating.clone(),
                state.model_generations.clone(),
            )
        };
        let mut catalogs: Vec<ProviderModels> = thread::scope(|scope| {
            let reads: Vec<_> = adapters
                .iter()
                .map(|adapter| {
                    scope.spawn(|| ProviderModels {
                        compacts_idle_threads: adapter.compacts_idle_threads(),
                        ..adapter.models()
                    })
                })
                .collect();
            reads
                .into_iter()
                .filter_map(|read| read.join().ok())
                .collect()
        });
        let offering: Vec<_> = adapters
            .iter()
            .filter(|adapter| adapter.offers_models())
            .collect();
        let mut state = lock(&self.state);
        for catalog in &mut catalogs {
            let provider = catalog.provider.clone();
            let current = offering
                .iter()
                .find(|adapter| adapter.provider() == provider)
                .is_some_and(|adapter| state.is_current_adapter(adapter))
                && state.model_generation(&provider)
                    == generations.get(&provider).copied().unwrap_or_default();
            if !current {
                catalog.models.clear();
                catalog.default_model = None;
            }
            if catalog.models.is_empty() {
                let offers = offering
                    .iter()
                    .any(|adapter| adapter.provider() == provider);
                if let Some(kept) = offers.then(|| state.models_unread(&provider)).flatten() {
                    *catalog = ProviderModels {
                        compacts_idle_threads: catalog.compacts_idle_threads,
                        ..kept
                    };
                }
                continue;
            }
            match provider_cache::write(&state.provider_cache_dir, catalog) {
                Ok(()) => {
                    state.stale_kept_models.remove(&provider);
                }
                Err(error) => {
                    eprintln!("hoshi: failed to keep the models of {provider}: {error}");
                }
            }
        }
        catalogs.extend(
            updating
                .iter()
                .filter_map(|provider| state.models_unread(provider)),
        );
        drop(state);
        catalogs.sort_by_key(|catalog| catalog.provider != DEFAULT_PROVIDER);
        catalogs
    }

    /// Every enabled provider's models as known without running a CLI, the default provider
    /// first: its offline catalog, then what [`Engine::provider_models`] last kept. Providers
    /// with neither are left out.
    pub fn known_provider_models(&self) -> Vec<ProviderModels> {
        let adapters: Vec<_> = {
            let state = lock(&self.state);
            state
                .adapters
                .iter()
                .map(|adapter| (adapter.clone(), state.kept_models(adapter.provider())))
                .collect()
        };
        let mut catalogs: Vec<ProviderModels> = adapters
            .into_iter()
            .filter_map(|(adapter, kept)| {
                let catalog = adapter
                    .live_catalog()
                    .or_else(|| provider_cache::hydrate(adapter.offline_models(), kept))?;
                Some(ProviderModels {
                    compacts_idle_threads: adapter.compacts_idle_threads(),
                    ..catalog
                })
            })
            .collect();
        catalogs.sort_by_key(|catalog| catalog.provider != DEFAULT_PROVIDER);
        catalogs
    }

    /// The default provider's limits last read or reported, possibly in an earlier run,
    /// without asking it.
    pub fn known_usage_limits(&self) -> Option<UsageLimits> {
        self.known_usage_limits_of(DEFAULT_PROVIDER)
    }

    /// Provider `provider`'s limits last read or reported, possibly in an earlier run, without
    /// asking it.
    pub fn known_usage_limits_of(&self, provider: &str) -> Option<UsageLimits> {
        lock(&self.state).usage_limits.get(provider).cloned()
    }

    /// The default provider plan's limits; see [`Engine::usage_limits_of`].
    pub fn usage_limits(&self, force: bool) -> Option<UsageLimits> {
        self.usage_limits_of(DEFAULT_PROVIDER, force)
    }

    /// Provider `provider`'s plan limits, asking it unless it answered within the last minute.
    /// `force` always waits for an answer given after the call. `None` when it can't say or
    /// isn't enabled.
    pub fn usage_limits_of(&self, provider: &str, force: bool) -> Option<UsageLimits> {
        check_usage_limits(&self.state, &self.usage_probes, provider, force)
    }

    /// The enabled providers that can read their plan's limits, in the order they were set.
    pub fn usage_limit_providers(&self) -> Vec<String> {
        lock(&self.state)
            .adapters
            .iter()
            .filter(|adapter| adapter.reports_usage_limits())
            .map(|adapter| adapter.provider().to_owned())
            .collect()
    }

    /// Spends the default provider's next banked reset; see [`Engine::spend_banked_reset_of`].
    pub fn spend_banked_reset(&self) -> BankedResetSpend {
        self.spend_banked_reset_of(DEFAULT_PROVIDER)
    }

    /// Spends provider `provider`'s next banked reset, then reads its limits again. Reaches
    /// the network.
    pub fn spend_banked_reset_of(&self, provider: &str) -> BankedResetSpend {
        self.spend_banked_grant(provider, None)
    }

    /// Spends a banked reset of `provider`'s grant `grant_id`, one its limits list, or its
    /// next one when `None`; then reads its limits again. Reaches the network.
    pub fn spend_banked_grant(&self, provider: &str, grant_id: Option<&str>) -> BankedResetSpend {
        let mut pending = self
            .reset_spend
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (adapter, grant) = {
            let state = lock(&self.state);
            let grant = state
                .usage_limits
                .get(provider)
                .and_then(|limits| limits.banked_resets.as_ref())
                .filter(|banked| banked.count > 0)
                .and_then(|banked| match grant_id {
                    Some(id) => banked
                        .grants
                        .iter()
                        .any(|grant| grant.id == id && grant.resets > 0)
                        .then(|| id.to_owned()),
                    None => banked.next_grant_id.clone(),
                });
            (state.adapter_for(provider), grant)
        };
        let (Some(adapter), Some(grant)) = (adapter, grant) else {
            return BankedResetSpend::NoneLeft;
        };
        let key = (provider.to_owned(), grant);
        let request_id = pending.remove(&key).unwrap_or_else(delegation::new_id);
        let spend = adapter.spend_banked_reset(&key.1, &request_id);
        if !spend.settled() {
            pending.insert(key, request_id);
            return spend;
        }
        if matches!(spend, BankedResetSpend::Failed { .. }) {
            return spend;
        }
        let refreshed = check_usage_limits(&self.state, &self.usage_probes, provider, true);
        if spend == BankedResetSpend::Reset && refreshed.is_none() {
            return BankedResetSpend::Failed {
                reason: BankedResetFailure::LimitsUnread,
            };
        }
        spend
    }
}
