use super::*;
use hoshi_core::{PullRequest, PullRequestState};

struct StubForge {
    before_number: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    by_number: Mutex<HashMap<u32, Result<PullRequest, ForgeError>>>,
    by_branch: Mutex<HashMap<String, Result<Option<PullRequest>, ForgeError>>>,
}

impl StubForge {
    fn new() -> Self {
        Self {
            before_number: Mutex::new(None),
            before_lookup: Mutex::new(None),
            by_number: Mutex::new(HashMap::new()),
            by_branch: Mutex::new(HashMap::new()),
        }
    }

    fn set_pull_request(&self, pull_request: PullRequest) {
        self.by_number
            .lock()
            .unwrap()
            .insert(pull_request.number, Ok(pull_request.clone()));
        self.by_branch
            .lock()
            .unwrap()
            .insert(pull_request.head_branch.clone(), Ok(Some(pull_request)));
    }

    fn fail_number(&self, number: u32, error: ForgeError) {
        self.by_number.lock().unwrap().insert(number, Err(error));
    }

    fn fail_branch(&self, branch: &str, error: ForgeError) {
        self.by_branch
            .lock()
            .unwrap()
            .insert(branch.to_owned(), Err(error));
    }
}

impl Forge for StubForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }

    fn viewer(&self) -> Result<String, ForgeError> {
        Ok("dev".into())
    }

    fn pull_request_for_branch(
        &self,
        _: &RepositoryRef,
        branch: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        if let Some(hook) = self.before_lookup.lock().unwrap().take() {
            hook();
        }
        self.by_branch
            .lock()
            .unwrap()
            .get(branch)
            .cloned()
            .unwrap_or(Ok(None))
    }

    fn pull_request(&self, _: &RepositoryRef, number: u32) -> Result<PullRequest, ForgeError> {
        let hook = self.before_number.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.by_number
            .lock()
            .unwrap()
            .get(&number)
            .cloned()
            .unwrap_or(Err(ForgeError::NotFound))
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
        Err(ForgeError::NotFound)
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
        _: &PullRequestAction,
    ) -> Result<(), ForgeError> {
        Err(ForgeError::NotFound)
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

fn pull_request(number: u32, head: &str, base: &str, state: PullRequestState) -> PullRequest {
    PullRequest {
        forge: ForgeKind::Github,
        number,
        title: format!("Change #{number}"),
        url: format!("https://github.com/acme/shop/pull/{number}"),
        author: Some("dev".into()),
        head_branch: head.into(),
        head_sha: None,
        base_branch: base.into(),
        state,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 1,
        deletions: 0,
        updated_at: "2026-12-08T12:00:00Z".into(),
    }
}

fn attach_forge(harness: &Harness, forge: Arc<StubForge>) {
    harness.engine.set_forges(vec![forge]);
    lock(&harness.engine.state).repositories.insert(
        "p".into(),
        RepositoryRef {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            owner: "acme".into(),
            name: "shop".into(),
        },
    );
}

fn cache_pull_request(harness: &Harness, thread_id: &str, pr: PullRequest) {
    lock(&harness.engine.state).pull_requests.record(
        thread_id,
        ForgeKind::Github,
        Ok(Some(pr)),
        false,
        Instant::now(),
        chrono::Utc::now(),
    );
}

fn wait_branch_checks(harness: &Harness) {
    wait_until(|| lock(&harness.engine.state).branch_checks.is_empty());
}

#[test]
fn late_empty_sync_preserves_new_pull_request_and_pending_check() {
    let repo = git::tests::temp_repository("engine-late-sync");
    let harness = Harness::new(
        "late-sync",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    attach_forge(&harness, Arc::new(StubForge::new()));
    let mut state = lock(&harness.engine.state);
    state.pull_requests.check_soon("t");
    let (job, revision) = state.due_pull_request_jobs().pop().unwrap();
    let PullRequestSource::Branch(branch) = &job.source else {
        panic!()
    };
    let empty = job.forge.pull_request_for_branch(&job.repository, branch);
    assert!(matches!(empty, Ok(None)));
    let open = pull_request(42, branch, "base", PullRequestState::Open);
    state.record_pull_request(&job, Ok(Some(open.clone())));
    state.pull_requests.check_soon("t");
    assert!(
        state
            .apply_pull_request_sync(&job, revision, empty)
            .is_none()
    );
    assert_eq!(state.pull_requests.get("t"), Some(&open));
    let (fresh, revision) = state.due_pull_request_jobs().pop().unwrap();
    assert!(
        state
            .apply_pull_request_sync(&fresh, revision, Ok(None))
            .is_some()
    );
    assert!(state.pull_requests.get("t").is_none());
}

#[test]
fn a_read_from_before_a_change_is_not_taken_for_the_state_after_it() {
    let repo = git::tests::temp_repository("engine-read-before-change");
    let harness = Harness::new(
        "read-before-change",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    attach_forge(&harness, Arc::new(StubForge::new()));
    let mut state = lock(&harness.engine.state);
    state.pull_requests.check_soon("t");
    let (job, revision) = state.due_pull_request_jobs().pop().unwrap();
    let PullRequestSource::Branch(branch) = &job.source else {
        panic!()
    };
    let draft = pull_request(42, branch, "base", PullRequestState::Draft);
    let ready = pull_request(42, branch, "base", PullRequestState::Open);
    state.pull_requests.note_change("t");
    assert!(
        state
            .apply_pull_request_sync(&job, revision, Ok(Some(draft)))
            .is_none()
    );
    let (fresh, revision) = state.due_pull_request_jobs().pop().unwrap();
    assert!(
        state
            .apply_pull_request_sync(&fresh, revision, Ok(Some(ready.clone())))
            .is_some()
    );
    assert_eq!(state.pull_requests.get("t"), Some(&ready));
}

#[test]
fn merging_and_returning_to_base_mid_turn_keeps_the_merged_pull_request() {
    let repo = git::tests::temp_repository("engine-merged-return");
    let harness = Harness::new(
        "merged-return",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    let open = pull_request(42, "fix/cache-key", "main", PullRequestState::Open);
    forge.set_pull_request(open.clone());
    git_in(&harness.root, &["switch", "-c", "fix/cache-key"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/cache-key"));

    cache_pull_request(&harness, "t", open);
    lock(&harness.engine.state).watch_pull_request("t").unwrap();
    assert!(harness.thread("t").watching_pull_request);

    harness.send("t", "m1", "merge it");
    wait_until(|| harness.thread("t").active_turn_id.is_some());
    lock(&harness.engine.state).watch_pull_request("t").unwrap();
    assert!(harness.thread("t").watching_pull_request);

    let merged = pull_request(42, "fix/cache-key", "main", PullRequestState::Merged);
    forge.set_pull_request(merged);
    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/cache-key"]);

    refresh_projects(
        &Arc::downgrade(&harness.engine.state),
        &[ProjectGitChange {
            project_id: "p".into(),
            config_changed: false,
        }],
    );
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    assert!(!harness.thread("t").watching_pull_request);
    let cached = lock(&harness.engine.state)
        .pull_requests
        .get("t")
        .cloned()
        .expect("merged pull request stays on the thread");
    assert_eq!(cached.number, 42);
    assert_eq!(cached.state, PullRequestState::Merged);
    assert_eq!(cached.head_branch, "fix/cache-key");
    assert!(
        lock(&harness.engine.state)
            .due_pull_request_jobs()
            .is_empty()
    );

    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((42, PullRequestState::Merged))
    );
}

#[test]
fn uncached_merged_pull_request_survives_checkout_before_branch_delete() {
    let repo = git::tests::temp_repository("engine-merged-uncached");
    let harness = Harness::new(
        "merged-uncached",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/quick-patch"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(
        harness.thread("t").branch.as_deref(),
        Some("fix/quick-patch")
    );

    forge.set_pull_request(pull_request(
        43,
        "fix/quick-patch",
        "main",
        PullRequestState::Merged,
    ));
    git_in(&harness.root, &["switch", "main"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(
        harness.thread("t").branch.as_deref(),
        Some("fix/quick-patch")
    );
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((43, PullRequestState::Merged))
    );

    git_in(&harness.root, &["branch", "-D", "fix/quick-patch"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);

    assert_eq!(harness.thread("t").branch, None);
    let cached = lock(&harness.engine.state)
        .pull_requests
        .get("t")
        .cloned()
        .expect("merged pull request is discovered and kept");
    assert_eq!(cached.number, 43);
    assert_eq!(cached.state, PullRequestState::Merged);
    assert_eq!(cached.head_branch, "fix/quick-patch");
}

#[test]
fn switching_to_base_while_the_pull_request_is_still_open_updates_the_branch() {
    let repo = git::tests::temp_repository("engine-open-switch-base");
    let harness = Harness::new(
        "open-switch-base",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/still-open"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);

    let open = pull_request(44, "fix/still-open", "main", PullRequestState::Open);
    forge.set_pull_request(open.clone());
    cache_pull_request(&harness, "t", open);

    git_in(&harness.root, &["switch", "main"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
}

#[test]
fn starting_and_merging_a_second_branch_discovers_its_pull_request_despite_stale_cache() {
    let repo = git::tests::temp_repository("engine-merged-second-branch");
    let harness = Harness::new(
        "merged-second-branch",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/first"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let first = pull_request(45, "fix/first", "main", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    cache_pull_request(&harness, "t", first);

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/first"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    git_in(&harness.root, &["switch", "-c", "feat/second"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("feat/second"));

    forge.set_pull_request(pull_request(
        46,
        "feat/second",
        "main",
        PullRequestState::Merged,
    ));
    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "feat/second"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    let cached = lock(&harness.engine.state)
        .pull_requests
        .get("t")
        .cloned()
        .expect("second merged pull request replaces stale cache");
    assert_eq!(cached.number, 46);
    assert_eq!(cached.head_branch, "feat/second");
}

#[test]
fn transient_forge_error_recovers_via_sync_loop_and_not_found_updates_branch() {
    let repo = git::tests::temp_repository("engine-merged-forge-err");
    let harness = Harness::new(
        "merged-forge-err",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/offline"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let open = pull_request(47, "fix/offline", "main", PullRequestState::Open);
    forge.fail_number(47, ForgeError::Network("offline".into()));
    forge.fail_branch("fix/offline", ForgeError::Network("offline".into()));
    cache_pull_request(&harness, "t", open);

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/offline"]);
    read_root_branches(&Arc::downgrade(&harness.engine.state), &["p".into()]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/offline"));
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| pr.number),
        Some(47)
    );

    forge.set_pull_request(pull_request(
        47,
        "fix/offline",
        "main",
        PullRequestState::Merged,
    ));
    {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.check_soon("t");
        state.wake_sync();
    }
    wait_until(|| harness.thread("t").branch.is_none());
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((47, PullRequestState::Merged))
    );

    git_in(&harness.root, &["switch", "-c", "fix/gone"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let gone = pull_request(48, "fix/gone", "main", PullRequestState::Open);
    cache_pull_request(&harness, "t", gone);
    forge.fail_number(48, ForgeError::NotFound);

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/gone"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
}

#[test]
fn worktree_thread_returning_to_base_keeps_its_branch() {
    let repo = git::tests::temp_repository("engine-wt-return-base");
    let harness = Harness::new(
        "wt-return-base",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness
        .create_thread("w1234567-rest", ThreadWorkspace::NewWorktree)
        .unwrap();
    let worktree = harness.thread("w1234567-rest").worktree_path.unwrap();
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "other"]);
    let head = harness.thread("w1234567-rest").branch.unwrap();
    let merged = pull_request(49, &head, "main", PullRequestState::Merged);
    forge.set_pull_request(merged.clone());
    cache_pull_request(&harness, "w1234567-rest", merged);

    git_in(&worktree, &["switch", "main"]);
    git_in(&worktree, &["branch", "-D", &head]);
    read_branches(
        &Arc::downgrade(&harness.engine.state),
        &["w1234567-rest".into()],
    );

    assert_eq!(
        harness.thread("w1234567-rest").branch.as_deref(),
        Some("main")
    );
    let _ = git::remove_worktree(&harness.root, &worktree);
}

#[test]
fn explicit_switch_branch_to_base_overrides_finished_pull_request_guard() {
    let repo = git::tests::temp_repository("engine-explicit-switch");
    let harness = Harness::new(
        "explicit-switch",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/done"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let closed = pull_request(50, "fix/done", "main", PullRequestState::Closed);
    forge.set_pull_request(closed.clone());
    cache_pull_request(&harness, "t", closed);

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/done"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    harness.engine.switch_branch("t", "main").unwrap();
    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
}

#[test]
fn returning_to_default_branch_after_merging_into_non_default_base_preserves_pr() {
    let repo = git::tests::temp_repository("engine-non-default-base");
    let harness = Harness::new(
        "non-default-base",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["branch", "release/v2"]);
    git_in(&harness.root, &["switch", "-c", "fix/release-bug"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let open = pull_request(51, "fix/release-bug", "release/v2", PullRequestState::Open);
    forge.set_pull_request(open.clone());
    cache_pull_request(&harness, "t", open);

    forge.set_pull_request(pull_request(
        51,
        "fix/release-bug",
        "release/v2",
        PullRequestState::Merged,
    ));
    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/release-bug"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((51, PullRequestState::Merged))
    );
}

#[test]
fn finish_branch_pull_request_check_retries_when_cwd_changed() {
    let repo = git::tests::temp_repository("engine-check-cwd-moved");
    let harness = Harness::new(
        "check-cwd-moved",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let check = state::BranchPullRequestCheck {
        old: "fix/a".into(),
        new: "main".into(),
        generation: 1,
        number: Some(52),
        default_branch: Some("main".into()),
        forge,
        repository: RepositoryRef {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            owner: "acme".into(),
            name: "shop".into(),
        },
    };
    lock(&harness.engine.state)
        .branch_checks
        .insert("t".into(), ("fix/a".into(), "main".into(), 1));

    let done = lock(&harness.engine.state).finish_branch_pull_request_check(
        "t",
        "/other/folder",
        check,
        true,
        Some("main".into()),
        Ok(None),
    );

    assert!(!done);
    assert!(lock(&harness.engine.state).branch_checks.is_empty());
}

#[test]
fn in_flight_branch_check_from_previous_repository_is_discarded() {
    let repo = git::tests::temp_repository("engine-branch-check-repo-change");
    let harness = Harness::new(
        "branch-check-repo-change",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());
    git_in(&harness.root, &["switch", "-c", "fix/old"]);
    lock(&harness.engine.state).commit_branch_read("t", Some("fix/old".into()));

    let old_repo = lock(&harness.engine.state).repositories["p"].clone();
    let new_repo = RepositoryRef {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        owner: "acme".into(),
        name: "other".into(),
    };
    let check = state::BranchPullRequestCheck {
        old: "fix/old".into(),
        new: "main".into(),
        generation: 7,
        number: Some(42),
        default_branch: Some("main".into()),
        forge: forge.clone(),
        repository: old_repo.clone(),
    };
    {
        let mut state = lock(&harness.engine.state);
        state
            .branch_checks
            .insert("t".into(), ("fix/old".into(), "main".into(), 7));
        state.set_repository("p", new_repo.clone());
        assert!(state.branch_checks.is_empty());
        let done = state.finish_branch_pull_request_check(
            "t",
            &harness.root,
            check,
            true,
            Some("main".into()),
            Ok(Some(pull_request(
                42,
                "fix/old",
                "main",
                PullRequestState::Merged,
            ))),
        );
        assert!(done);
    }
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/old"));

    // Even if a replacement check reused the same branch pair, an old repository result is rejected.
    let stale_check = state::BranchPullRequestCheck {
        old: "fix/old".into(),
        new: "main".into(),
        generation: 8,
        number: Some(42),
        default_branch: Some("main".into()),
        forge,
        repository: old_repo,
    };
    {
        let mut state = lock(&harness.engine.state);
        state
            .branch_checks
            .insert("t".into(), ("fix/old".into(), "main".into(), 8));
        let done = state.finish_branch_pull_request_check(
            "t",
            &harness.root,
            stale_check,
            false,
            Some("main".into()),
            Err(ForgeError::RateLimited {
                retry_after_secs: 30,
            }),
        );
        assert!(done);
        assert!(state.branch_checks.is_empty());
        assert!(
            !state
                .pull_requests
                .is_paused(ForgeKind::Github, Instant::now())
        );
    }
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/old"));
}

#[test]
fn uncached_transient_error_retains_deleted_branch_for_sync_recovery() {
    let repo = git::tests::temp_repository("engine-uncached-err");
    let harness = Harness::new(
        "uncached-err",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/uncached-err"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    forge.fail_branch("fix/uncached-err", ForgeError::Network("offline".into()));

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/uncached-err"]);
    read_root_branches(&Arc::downgrade(&harness.engine.state), &["p".into()]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(
        harness.thread("t").branch.as_deref(),
        Some("fix/uncached-err")
    );
    let second = lock(&harness.engine.state).plan_branch_read(
        "t",
        &harness.root,
        Some("fix/uncached-err"),
        Some("main".into()),
        true,
        Some("main".into()),
    );
    assert!(matches!(second, state::BranchRead::Done));

    forge.set_pull_request(pull_request(
        53,
        "fix/uncached-err",
        "main",
        PullRequestState::Merged,
    ));
    {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.check_soon("t");
        state.wake_sync();
    }
    wait_until(|| harness.thread("t").branch.is_none());
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((53, PullRequestState::Merged))
    );
}

#[test]
fn superseded_branch_check_does_not_overwrite_return_to_feature() {
    let repo = git::tests::temp_repository("engine-aba-check");
    let harness = Harness::new(
        "aba-check",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["switch", "-c", "fix/aba"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let open = pull_request(54, "fix/aba", "main", PullRequestState::Open);
    forge.set_pull_request(open.clone());
    cache_pull_request(&harness, "t", open.clone());

    let plan = lock(&harness.engine.state).plan_branch_read(
        "t",
        &harness.root,
        Some("fix/aba"),
        Some("main".into()),
        false,
        Some("main".into()),
    );
    let state::BranchRead::CheckPullRequest(check) = plan else {
        panic!("expected a pending pull request check");
    };

    let back = lock(&harness.engine.state).plan_branch_read(
        "t",
        &harness.root,
        Some("fix/aba"),
        Some("fix/aba".into()),
        false,
        Some("main".into()),
    );
    assert!(matches!(back, state::BranchRead::Done));

    let done = lock(&harness.engine.state).finish_branch_pull_request_check(
        "t",
        &harness.root,
        check,
        false,
        Some("fix/aba".into()),
        Ok(Some(open)),
    );
    assert!(done);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/aba"));
}

#[test]
fn reused_branch_name_queries_forge_instead_of_reusing_previous_finished_pr() {
    let repo = git::tests::temp_repository("engine-reused-branch");
    let harness = Harness::new(
        "reused-branch",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    let first = pull_request(55, "fix/reused", "main", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    cache_pull_request(&harness, "t", first);

    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    let second = pull_request(56, "fix/reused", "main", PullRequestState::Merged);
    forge.set_pull_request(second);
    git_in(&harness.root, &["switch", "main"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((56, PullRequestState::Merged))
    );
}

#[test]
fn reused_branch_returning_to_non_default_cached_base_still_queries_forge() {
    let repo = git::tests::temp_repository("engine-reused-non-default-base");
    let harness = Harness::new(
        "reused-non-default-base",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    let first = pull_request(57, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    git_in(&harness.root, &["branch", "release"]);
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    cache_pull_request(&harness, "t", first);

    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    let second = pull_request(58, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(second);
    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((58, PullRequestState::Merged))
    );
}

#[test]
fn stale_sync_no_match_does_not_reconcile_a_different_branch() {
    let repo = git::tests::temp_repository("engine-stale-sync-none");
    let harness = Harness::new(
        "stale-sync-none",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    git_in(&harness.root, &["switch", "-c", "fix/b"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    git_in(&harness.root, &["switch", "main"]);
    read_root_branches(&Arc::downgrade(&harness.engine.state), &["p".into()]);

    assert_eq!(
        lock(&harness.engine.state).deleted_root_branch_after_sync("t", "fix/a", true),
        None
    );
    assert!(
        lock(&harness.engine.state)
            .deleted_root_branch_after_sync("t", "fix/b", true)
            .is_some()
    );
}

#[test]
fn reused_branch_sync_error_does_not_clear_branch_with_stale_finished_pr() {
    let repo = git::tests::temp_repository("engine-reused-sync-err");
    let harness = Harness::new(
        "reused-sync-err",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    git_in(&harness.root, &["branch", "release"]);
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    let first = pull_request(59, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    cache_pull_request(&harness, "t", first);

    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    forge.fail_branch("fix/reused", ForgeError::Network("offline".into()));
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_root_branches(&Arc::downgrade(&harness.engine.state), &["p".into()]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(
        lock(&harness.engine.state).deleted_root_branch_after_sync("t", "fix/reused", false),
        None
    );
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    forge.set_pull_request(pull_request(
        60,
        "fix/reused",
        "release",
        PullRequestState::Merged,
    ));
    {
        let mut state = lock(&harness.engine.state);
        state.pull_requests.check_soon("t");
        state.wake_sync();
    }
    wait_until(|| harness.thread("t").branch.is_none());
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((60, PullRequestState::Merged))
    );
}

#[test]
fn reused_branch_keeps_reused_marker_when_sync_returns_previous_finished_pr() {
    let repo = git::tests::temp_repository("engine-reused-stale-sync");
    let harness = Harness::new(
        "reused-stale-sync",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    let first = pull_request(61, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    git_in(&harness.root, &["branch", "release"]);
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    cache_pull_request(&harness, "t", first.clone());

    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    {
        let mut state = lock(&harness.engine.state);
        let (target_forge, repository) = state.pull_request_target_of("t").unwrap();
        let job = PullRequestJob {
            thread_id: "t".into(),
            source: crate::PullRequestSource::Branch("fix/reused".into()),
            repository,
            forge: target_forge,
        };
        state.record_pull_request(&job, Ok(Some(first)));
        assert_eq!(state.reused_branches.get("t").copied(), Some(61));
    }

    let second = pull_request(62, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(second);
    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch, None);
    assert!(lock(&harness.engine.state).reused_branches.is_empty());
    assert_eq!(
        lock(&harness.engine.state)
            .pull_requests
            .get("t")
            .map(|pr| (pr.number, pr.state)),
        Some((62, PullRequestState::Merged))
    );
}

#[test]
fn reused_branch_returning_without_new_pr_switches_to_base_instead_of_reusing_stale_pr() {
    let repo = git::tests::temp_repository("engine-reused-no-new-pr");
    let harness = Harness::new(
        "reused-no-new-pr",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    harness.wait_for(|event| match event {
        Event::ThreadBranchSet { thread_id, .. } if thread_id == "t" => Some(()),
        _ => None,
    });
    let forge = Arc::new(StubForge::new());
    attach_forge(&harness, forge.clone());

    let first = pull_request(63, "fix/reused", "release", PullRequestState::Merged);
    forge.set_pull_request(first.clone());
    git_in(&harness.root, &["branch", "release"]);
    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    cache_pull_request(&harness, "t", first);

    git_in(&harness.root, &["switch", "release"]);
    git_in(&harness.root, &["branch", "-D", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch, None);

    git_in(&harness.root, &["switch", "-c", "fix/reused"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    assert_eq!(harness.thread("t").branch.as_deref(), Some("fix/reused"));

    git_in(&harness.root, &["switch", "release"]);
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    wait_branch_checks(&harness);

    assert_eq!(harness.thread("t").branch.as_deref(), Some("release"));
    assert!(lock(&harness.engine.state).reused_branches.is_empty());
}

#[test]
fn linking_a_delegated_pr_survives_branch_sync_without_switching_or_watching() {
    let repo = git::tests::temp_repository("link-pr");
    let harness = Harness::new(
        "link-pr",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let weak = Arc::downgrade(&harness.engine.state);
    read_branches(&weak, &["t".into()]);
    let forge = Arc::new(StubForge::new());
    let pr = pull_request(42, "feature", "main", PullRequestState::Open);
    forge.set_pull_request(pr.clone());
    attach_forge(&harness, forge);
    let call = |tool, url: &str| {
        pull_request_link::call(&weak, "t", tool, &serde_json::json!({"url":url}))
    };
    assert!(call("link_pull_request", "https://github.com/acme/other/pull/42").is_err());
    lock(&harness.engine.state)
        .repositories
        .get_mut("p")
        .unwrap()
        .owner = "Acme".into();
    call("link_pull_request", "https://github.com/acme/Shop/pull/42").unwrap();
    assert_eq!(harness.thread("t").branch.as_deref(), Some("main"));
    assert!(!harness.thread("t").watching_pull_request);
    {
        let mut state = lock(&harness.engine.state);
        let (forge, repository) = state.pull_request_target_of("t").unwrap();
        let mut job = PullRequestJob {
            thread_id: "t".into(),
            source: PullRequestSource::Branch("main".into()),
            repository,
            forge,
        };
        state.record_pull_request(&job, Ok(None));
        assert_eq!(state.pull_requests.number("t"), Some(42));
        job.source = PullRequestSource::Linked(42);
        let mut updated = pr.clone();
        updated.title = "Updated".into();
        state.record_pull_request(&job, Ok(Some(updated.clone())));
        assert_eq!(state.pull_requests.get("t"), Some(&updated));
        assert_eq!(
            state.store.pull_request_links().unwrap(),
            vec![("t".into(), 42)]
        );
    }
    assert_eq!(call("watch_pull_request", "").unwrap()["number"], 42);
    assert!(call("unlink_pull_request", "").is_err());
    {
        let mut state = lock(&harness.engine.state);
        state.commit_branch_cleared("t");
        assert!(state.model.thread("t").unwrap().watching_pull_request);
        let mut other = state.repositories["p"].clone();
        other.name = "other".into();
        state.set_repository("p", other);
        state.pull_requests.check_soon("t");
        assert!(state.due_pull_request_jobs().is_empty());
        assert!(state.pull_request_target_of("t").is_none());
        assert!(state.project_forge("t").is_some());
        assert!(state.model.thread("t").unwrap().watching_pull_request);
    }
    lock(&harness.engine.state)
        .unwatch_pull_request("t")
        .unwrap();
    lock(&harness.engine.state).pending_wakes.insert(
        "t".into(),
        vec![Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 42,
                ..Default::default()
            },
            text: "closed".into(),
        }],
    );
    call("unlink_pull_request", "").unwrap();
    assert!(!lock(&harness.engine.state).pending_wakes.contains_key("t"));
    assert!(
        lock(&harness.engine.state)
            .store
            .pull_request_links()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_link_can_be_replaced_after_the_origin_changes() {
    let repo = git::tests::temp_repository("replace-origin");
    let harness = Harness::new(
        "replace-origin",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let mut pr = pull_request(43, "feature", "main", PullRequestState::Open);
    forge.set_pull_request(pr.clone());
    attach_forge(&harness, forge.clone());
    let engine = &harness.engine;
    engine.set_pull_request_link("t", Some(&pr.url)).unwrap();
    {
        let mut state = lock(&engine.state);
        let mut other = state.repositories["p"].clone();
        other.name = "another".into();
        let identity = state.pull_request_cache.identity("t");
        state.set_repository("p", other);
        assert!(!state.pull_request_cache.is_current("t", &identity));
        assert_eq!(
            state.store.pull_request_links().unwrap(),
            vec![("t".into(), 43)]
        );
        assert!(state.pull_request_target_of("t").is_none());
    }
    pr.url = "https://github.com/acme/another/pull/43".into();
    forge.set_pull_request(pr.clone());
    engine.set_pull_request_link("t", Some(&pr.url)).unwrap();
    assert_eq!(engine.pull_request_target("t").unwrap().1.name, "another");
}

#[test]
fn a_delayed_link_cannot_replace_a_restored_selection() {
    let repo = git::tests::temp_repository("link-order");
    let harness = Harness::new(
        "link-order",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let first = pull_request(41, "one", "main", PullRequestState::Open);
    let delayed = pull_request(42, "two", "main", PullRequestState::Open);
    forge.set_pull_request(first.clone());
    forge.set_pull_request(delayed.clone());
    attach_forge(&harness, forge.clone());
    let engine = &harness.engine;
    engine.set_pull_request_link("t", Some(&first.url)).unwrap();
    let weak = Arc::downgrade(&engine.state);
    *forge.before_number.lock().unwrap() = Some(Box::new(move || {
        pull_request_link::call(&weak, "t", "unlink_pull_request", &serde_json::json!({})).unwrap();
        pull_request_link::call(
            &weak,
            "t",
            "link_pull_request",
            &serde_json::json!({"url":first.url}),
        )
        .unwrap();
    }));
    assert!(matches!(
        engine.set_pull_request_link("t", Some(&delayed.url)),
        Err(CommandError::ThreadBusy { .. })
    ));
    assert_eq!(lock(&engine.state).pull_request_links["t"], 41);
}

#[test]
fn branch_sync_keeps_wakes_across_a_gap_and_rejects_a_previous_repository() {
    let repo = git::tests::temp_repository("wake-gap");
    let harness = Harness::new(
        "wake-gap",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    read_branches(&Arc::downgrade(&harness.engine.state), &["t".into()]);
    attach_forge(&harness, Arc::new(StubForge::new()));
    let mut state = lock(&harness.engine.state);
    let (forge, repository) = state.project_forge("t").unwrap();
    let job = PullRequestJob {
        thread_id: "t".into(),
        source: PullRequestSource::Branch("main".into()),
        repository,
        forge,
    };
    let open = pull_request(41, "main", "base", PullRequestState::Open);
    state.record_pull_request(&job, Ok(Some(open.clone())));
    assert_eq!(state.pull_requests.number("t"), Some(41));
    state.pending_wakes.insert(
        "t".into(),
        vec![Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 41,
                ..Default::default()
            },
            text: "review".into(),
        }],
    );
    state.record_pull_request(&job, Ok(None));
    assert_eq!(state.pull_requests.number("t"), None);
    state.record_pull_request(&job, Ok(Some(open.clone())));
    assert_eq!(state.pending_wakes["t"].len(), 1);
    state.record_pull_request(
        &job,
        Ok(Some(pull_request(
            42,
            "main",
            "base",
            PullRequestState::Open,
        ))),
    );
    assert!(!state.pending_wakes.contains_key("t"));
    let mut other = job.repository.clone();
    other.name = "another".into();
    let identity = state.pull_request_cache.identity("t");
    state.watch_pull_request("t").unwrap();
    state.pending_wakes.insert(
        "t".into(),
        vec![Wake {
            update: hoshi_core::PullRequestUpdate {
                number: 42,
                ..Default::default()
            },
            text: "old review".into(),
        }],
    );
    state.set_repository("p", other.clone());
    state.record_pull_request(&job, Ok(Some(open)));
    assert_eq!(state.pull_requests.number("t"), None);
    assert!(!state.pull_request_cache.is_current("t", &identity));
    assert!(!state.model.thread("t").unwrap().watching_pull_request);
    assert!(!state.pending_wakes.contains_key("t"));
    let mut fresh = pull_request(42, "main", "base", PullRequestState::Open);
    fresh.url = "https://github.com/acme/another/pull/42".into();
    state.record_pull_request(
        &PullRequestJob {
            repository: other,
            ..job
        },
        Ok(Some(fresh.clone())),
    );
    assert_eq!(state.pull_requests.get("t"), Some(&fresh));
}

#[test]
fn a_link_lookup_cannot_outlive_a_workspace_operation() {
    let repo = git::tests::temp_repository("link-operation");
    let harness = Harness::new(
        "link-operation",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let pr = pull_request(42, "feature", "main", PullRequestState::Open);
    forge.set_pull_request(pr.clone());
    attach_forge(&harness, forge.clone());
    let shared = harness.engine.state.clone();
    *forge.before_number.lock().unwrap() = Some(Box::new(move || {
        let mut state = lock(&shared);
        let op = state.begin_op("t", &[]).unwrap();
        state.end_op(op, None).unwrap();
    }));
    assert!(matches!(
        harness.engine.set_pull_request_link("t", Some(&pr.url)),
        Err(CommandError::ThreadBusy { .. })
    ));
    assert!(!harness.engine.has_pull_request_link("t"));
}

#[test]
fn a_closed_link_blocks_both_publish_actions_before_any_git_work() {
    let repo = git::tests::temp_repository("linked-publish");
    let harness = Harness::new(
        "linked-publish",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let pr = pull_request(42, "feature", "main", PullRequestState::Closed);
    forge.set_pull_request(pr.clone());
    attach_forge(&harness, forge);
    harness
        .engine
        .set_pull_request_link("t", Some(&pr.url))
        .unwrap();
    for action in [
        GitAction::CreatePullRequest,
        GitAction::CommitPushPullRequest,
    ] {
        let request = GitActionRequest {
            action,
            message: None,
            paths: None,
            new_branch: false,
            draft: false,
        };
        assert_eq!(
            harness.engine.run_git_action("t", &request).unwrap_err(),
            CommandError::PullRequestLinked
        );
    }
}

#[test]
fn cleanup_reserves_the_thread_against_link_changes() {
    let repo = git::tests::temp_repository("busy-link");
    let harness = Harness::new(
        "busy-link",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let engine = &harness.engine;
    let op = lock(&engine.state).begin_op("t", &[]).unwrap();
    for url in [Some("https://github.com/acme/shop/pull/43"), None] {
        assert!(matches!(
            engine.set_pull_request_link("t", url),
            Err(CommandError::ThreadBusy { .. })
        ));
    }
    lock(&engine.state).end_op(op, None).unwrap();
    engine.set_pull_request_link("t", None).unwrap();
}

#[test]
fn watching_a_reopened_link_refreshes_by_number() {
    let repo = git::tests::temp_repository("watch-reopened");
    let harness = Harness::new(
        "watch-reopened",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let forge = Arc::new(StubForge::new());
    let mut pr = pull_request(43, "other", "main", PullRequestState::Closed);
    forge.set_pull_request(pr.clone());
    attach_forge(&harness, forge.clone());
    harness
        .engine
        .set_pull_request_link("t", Some(&pr.url))
        .unwrap();
    pr.state = PullRequestState::Open;
    forge.set_pull_request(pr);
    let weak = Arc::downgrade(&harness.engine.state);
    let result =
        pull_request_link::call(&weak, "t", "watch_pull_request", &serde_json::json!({})).unwrap();
    assert_eq!(result["number"], 43);
    assert!(harness.thread("t").watching_pull_request);
}

#[test]
fn watch_looks_up_a_new_pr_before_background_sync() {
    let repo = git::tests::temp_repository("watch-before-sync");
    let harness = Harness::new(
        "watch-before-sync",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let weak = Arc::downgrade(&harness.engine.state);
    read_branches(&weak, &["t".into()]);
    let forge = Arc::new(StubForge::new());
    forge.set_pull_request(pull_request(7, "main", "release", PullRequestState::Open));
    attach_forge(&harness, forge);
    let result =
        pull_request_link::call(&weak, "t", "watch_pull_request", &serde_json::json!({})).unwrap();
    assert_eq!(result["number"], 7);
    assert!(harness.thread("t").watching_pull_request);
}

#[test]
fn watch_retries_when_an_empty_poll_finishes_during_lookup() {
    let repo = git::tests::temp_repository("watch-race");
    let harness = Harness::new(
        "watch-race",
        repo,
        Store::open_in_memory().unwrap(),
        Vec::new(),
    );
    let weak = Arc::downgrade(&harness.engine.state);
    read_branches(&weak, &["t".into()]);
    let forge = Arc::new(StubForge::new());
    forge.set_pull_request(pull_request(7, "main", "release", PullRequestState::Open));
    let shared = weak.clone();
    *forge.before_lookup.lock().unwrap() = Some(Box::new(move || {
        lock(&shared.upgrade().unwrap()).pull_requests.record(
            "t",
            ForgeKind::Github,
            Ok(None),
            false,
            Instant::now(),
            chrono::Utc::now(),
        );
    }));
    attach_forge(&harness, forge);
    let result =
        pull_request_link::call(&weak, "t", "watch_pull_request", &serde_json::json!({})).unwrap();
    assert_eq!(result["number"], 7);
}

#[test]
fn one_sync_shares_lookups_only_for_the_same_source_and_repository() {
    let forge = Arc::new(StubForge::new());
    let job = |id: &str, name: &str, source| PullRequestJob {
        thread_id: id.into(),
        source,
        forge: forge.clone(),
        repository: RepositoryRef {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            owner: "acme".into(),
            name: name.into(),
        },
    };
    let branch = || PullRequestSource::Branch("feature".into());
    let jobs = [
        job("a", "shop", branch()),
        job("b", "shop", branch()),
        job("c", "tools", branch()),
        job("d", "shop", PullRequestSource::Linked(7)),
        job("e", "shop", PullRequestSource::Linked(7)),
    ];
    let mut reads = HashMap::new();
    assert_eq!(jobs[0].read_once(&mut reads), Ok(None));
    let pr = pull_request(7, "feature", "main", PullRequestState::Open);
    forge.set_pull_request(pr.clone());
    assert_eq!(jobs[1].read_once(&mut reads), Ok(None));
    assert_eq!(jobs[2].read_once(&mut reads), Ok(Some(pr.clone())));
    assert_eq!(jobs[3].read_once(&mut reads), Ok(Some(pr.clone())));
    forge.fail_number(7, ForgeError::NotFound);
    assert_eq!(jobs[4].read_once(&mut reads), Ok(Some(pr)));
    assert_eq!(
        jobs[4].read_once(&mut HashMap::new()),
        Err(ForgeError::NotFound)
    );
}
