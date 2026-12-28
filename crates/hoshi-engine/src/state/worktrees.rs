use crate::*;

pub(crate) enum BranchRead {
    Retry,
    Done,
    CheckPullRequest(BranchPullRequestCheck),
}

pub(crate) struct BranchPullRequestCheck {
    pub(crate) old: String,
    pub(crate) new: String,
    pub(crate) generation: u64,
    pub(crate) number: Option<u32>,
    pub(crate) default_branch: Option<String>,
    pub(crate) forge: Arc<dyn Forge>,
    pub(crate) repository: RepositoryRef,
}

fn is_return_target(
    pull_request: Option<&hoshi_core::PullRequest>,
    old: &str,
    new: &str,
    default_branch: Option<&str>,
) -> bool {
    match pull_request {
        Some(pr) => pr.base_branch == new || default_branch == Some(new),
        None => default_branch == Some(new) && default_branch != Some(old),
    }
}

impl State {
    /// Creates again the worktree a released thread had, before a message runs in it.
    /// Left to the git work that runs in its folder, if any, which starts the turn after.
    pub(crate) fn restore_released_worktree(&self, thread_id: &str) -> Result<(), CommandError> {
        let released = self.model.thread(thread_id).is_some_and(|thread| {
            thread.worktree_released
                && !thread
                    .worktree_path
                    .as_deref()
                    .is_some_and(|path| self.folder_ops.contains(&git::normalize(path)))
        });
        if !released {
            return Ok(());
        }
        self.restore_worktree(thread_id)
    }

    /// Creates the thread's worktree again from its branch when its folder is gone.
    pub(crate) fn restore_worktree(&self, thread_id: &str) -> Result<(), CommandError> {
        let Some(thread) = self.model.thread(thread_id) else {
            return Ok(());
        };
        let Some(path) = thread
            .worktree_path
            .as_deref()
            .filter(|_| !thread.worktree_adopted)
        else {
            return Ok(());
        };
        if Path::new(path).is_dir() {
            return Ok(());
        }
        let failed = |detail: String| CommandError::WorktreeFailed { detail };
        let branch = thread
            .branch
            .as_deref()
            .ok_or_else(|| failed("the thread has no branch to check out".into()))?;
        let root = self.project_root(thread)?;
        git::restore_worktree(&root, path, branch).map_err(failed)
    }

    /// The thread, its project root, and whether it is free to have its workspace removed.
    pub(crate) fn removable(
        &self,
        thread_id: &str,
    ) -> Result<(&hoshi_core::Thread, String), CommandError> {
        let thread = self
            .model
            .thread(thread_id)
            .ok_or_else(|| CommandError::ThreadNotFound {
                thread_id: thread_id.to_owned(),
            })?;
        if thread.active_turn_id.is_some() {
            return Err(CommandError::ThreadBusy {
                thread_id: thread_id.to_owned(),
            });
        }
        if thread.worktree_adopted {
            return Err(CommandError::WorktreeAdopted {
                thread_id: thread_id.to_owned(),
            });
        }
        if let Some(other) = self.sharing_worktree(thread, &[]) {
            return Err(CommandError::WorktreeShared {
                thread_id: thread_id.to_owned(),
                other_thread_id: other.to_owned(),
            });
        }
        let root = self.project_root(thread)?;
        Ok((thread, root))
    }

    /// Another thread that works in `thread`'s worktree as its own, such as a fork, besides
    /// those in `leaving`.
    pub(crate) fn sharing_worktree(
        &self,
        thread: &hoshi_core::Thread,
        leaving: &[String],
    ) -> Option<&str> {
        let path = git::normalize(thread.worktree_path.as_deref()?);
        self.model
            .threads()
            .filter(|other| other.id != thread.id && !other.worktree_adopted)
            .filter(|other| !leaving.contains(&other.id))
            .find(|other| {
                other
                    .worktree_path
                    .as_deref()
                    .is_some_and(|other| git::normalize(other) == path)
            })
            .map(|other| other.id.as_str())
    }

    /// The other threads that run in `thread`'s project root, and so change branch with it.
    /// Refused while one of them works.
    pub(crate) fn root_threads_sharing(
        &self,
        thread: &hoshi_core::Thread,
    ) -> Result<Vec<String>, CommandError> {
        let sharing = self.model.threads().filter(|other| {
            other.id != thread.id
                && other.project_id == thread.project_id
                && other.worktree_path.is_none()
        });
        let mut ids = Vec::new();
        for other in sharing {
            if other.active_turn_id.is_some() {
                return Err(CommandError::ThreadBusy {
                    thread_id: other.id.clone(),
                });
            }
            ids.push(other.id.clone());
        }
        Ok(ids)
    }

    /// A thread other than `thread_id` whose turn runs in `folder`.
    pub(crate) fn working_in(&self, folder: &str, thread_id: &str) -> Option<String> {
        let folder = git::normalize(folder);
        self.model
            .threads()
            .filter(|other| other.id != thread_id && other.active_turn_id.is_some())
            .find(|other| {
                self.model
                    .thread_cwd(&other.id)
                    .is_some_and(|cwd| git::normalize(cwd) == folder)
            })
            .map(|other| other.id.clone())
    }

    /// The root of the thread's project; a chat has none, so it has no worktree either.
    pub(crate) fn project_root(&self, thread: &hoshi_core::Thread) -> Result<String, CommandError> {
        let project_id =
            thread
                .project_id
                .as_deref()
                .ok_or_else(|| CommandError::NothingToClean {
                    thread_id: thread.id.clone(),
                })?;
        self.model
            .project(project_id)
            .map(|project| project.workspace_root.clone())
            .ok_or_else(|| CommandError::ProjectNotFound {
                project_id: project_id.to_owned(),
            })
    }

    /// Removes a worktree folder, refusing when that would lose uncommitted work. A folder
    /// already gone only leaves git's record of it, which is pruned.
    pub(crate) fn remove_clean_worktree(
        root: &str,
        path: &str,
        thread_id: &str,
    ) -> Result<(), CommandError> {
        if !Path::new(path).is_dir() {
            git::prune_worktrees(root);
            return Ok(());
        }
        let git_failed = |detail: String| CommandError::GitFailed { detail };
        if !git::is_clean(path).map_err(git_failed)? {
            return Err(CommandError::WorktreeDirty {
                thread_id: thread_id.to_owned(),
            });
        }
        if let Some(reason) = git::lock_reason(root, path) {
            // Claude Code locks the worktrees it enters and leaves the lock behind.
            if !worktree::is_stale_agent_lock(&reason) {
                return Err(CommandError::WorktreeLocked {
                    thread_id: thread_id.to_owned(),
                    reason,
                });
            }
            git::unlock_worktree(root, path).map_err(git_failed)?;
        }
        git::remove_worktree(root, path).map_err(git_failed)
    }

    /// A worktree for a new thread: on the branch `workspace` names, or a new `hoshi/<id>`.
    pub(crate) fn create_worktree(
        &self,
        thread_id: &str,
        project_id: &str,
        workspace: &ThreadWorkspace,
    ) -> Result<ThreadWorkspace, CommandError> {
        self.plan_worktree(thread_id, project_id, workspace)?
            .create()
    }

    /// Where a new thread's worktree goes; [`WorktreePlan::create`] makes it.
    pub(crate) fn plan_worktree(
        &self,
        thread_id: &str,
        project_id: &str,
        workspace: &ThreadWorkspace,
    ) -> Result<WorktreePlan, CommandError> {
        let project =
            self.model
                .project(project_id)
                .ok_or_else(|| CommandError::ProjectNotFound {
                    project_id: project_id.to_owned(),
                })?;
        let root = project.workspace_root.clone();
        if !git::is_repository(&root) {
            return Err(CommandError::NotAGitRepository { path: root });
        }
        let short_id: String = thread_id.chars().take(8).collect();
        let (branch, existing) = match workspace {
            ThreadWorkspace::BranchWorktree { branch } => (branch.clone(), true),
            ThreadWorkspace::NamedWorktree { branch } => {
                (branch.clone(), git::branch_tip(&root, branch).is_some())
            }
            _ => (format!("hoshi/{short_id}"), false),
        };
        let folder = format!(
            "{}-{}",
            slug(&project.title),
            project_id.chars().take(8).collect::<String>()
        );
        Ok(WorktreePlan {
            path: self.worktrees_dir.join(folder).join(&short_id),
            root,
            branch,
            existing,
            base: None,
        })
    }

    /// Whether the thread's worktree was released and its folder is gone.
    pub(crate) fn worktree_missing(&self, thread_id: &str) -> bool {
        self.model.thread(thread_id).is_some_and(|thread| {
            thread.worktree_released
                && thread
                    .worktree_path
                    .as_deref()
                    .is_some_and(|path| !Path::new(path).is_dir())
        })
    }

    /// Runs the project's setup in the thread's worktree, if it has one.
    pub(crate) fn start_worktree_setup(&self, thread_id: &str) {
        if let Some(launch) = self.setup_launch(thread_id) {
            self.run_worktree_setup(launch);
        }
    }

    pub(crate) fn setup_launch(&self, thread_id: &str) -> Option<SetupLaunch> {
        let thread = self.model.thread(thread_id)?;
        let worktree_path = thread.worktree_path.clone()?;
        let project = self.model.project(thread.project_id.as_deref()?)?;
        let setup = project.worktree_setup.clone()?;
        Some(SetupLaunch {
            thread_id: thread_id.to_owned(),
            project_root: project.workspace_root.clone(),
            worktree_path,
            files: setup.files,
            command: setup.command,
            wait: setup.wait,
        })
    }

    /// The messages a setup held are sent apart from its terminal, whose lock it ends under.
    pub(crate) fn run_worktree_setup(&self, launch: SetupLaunch) {
        let this = self.this.clone();
        let thread_id = launch.thread_id.clone();
        self.setups.start(launch, move |held| {
            let this = this.clone();
            let thread_id = thread_id.clone();
            thread::spawn(move || {
                let Some(state) = this.upgrade() else {
                    return;
                };
                let mut state = lock(&state);
                for command in held {
                    if let Err(error) = state.run_command(command) {
                        eprintln!("hoshi: failed to send a message held for setup: {error}");
                    }
                }
                state.start_next_queued(&thread_id);
            });
        })
    }

    /// Records an explicit user-initiated branch switch directly, bypassing merged-PR guards.
    pub(crate) fn record_switched_branch(
        &mut self,
        thread_id: &str,
        cwd: &str,
        branch: Option<String>,
    ) {
        self.branch_checks.remove(thread_id);
        if self.model.thread_cwd(thread_id) != Some(cwd) {
            return;
        }
        if self.thread_ops.contains_key(thread_id) || self.folder_ops.contains(&git::normalize(cwd))
        {
            return;
        }
        self.commit_branch_read(thread_id, branch);
    }

    /// Decides what to do with a branch read in `cwd`, asking the caller to check the forge off
    /// the lock when a root thread may have returned to its base/default branch after merging.
    pub(crate) fn plan_branch_read(
        &mut self,
        thread_id: &str,
        cwd: &str,
        expected_old: Option<&str>,
        branch: Option<String>,
        old_deleted: bool,
        default_branch: Option<String>,
    ) -> BranchRead {
        if self.model.thread_cwd(thread_id) != Some(cwd) {
            return BranchRead::Retry;
        }
        if self.thread_ops.contains_key(thread_id) || self.folder_ops.contains(&git::normalize(cwd))
        {
            return BranchRead::Done;
        }
        let Some(thread) = self.model.thread(thread_id) else {
            return BranchRead::Done;
        };
        if thread.branch.as_deref() != expected_old {
            return BranchRead::Retry;
        }
        if thread.worktree_released || thread.branch == branch {
            self.branch_checks.remove(thread_id);
            return BranchRead::Done;
        }
        if thread.worktree_path.is_some() || self.pull_request_links.contains_key(thread_id) {
            self.commit_branch_read(thread_id, branch);
            return BranchRead::Done;
        }
        let active_turn = thread.active_turn_id.is_some();
        let old_branch = thread.branch.clone();
        let pull_request = self.pull_requests.get(thread_id);
        match (old_branch, branch.clone()) {
            (None, Some(new))
                if pull_request.is_some_and(|pr| {
                    pr.state.is_finished()
                        && pr.head_branch != new
                        && is_return_target(
                            Some(pr),
                            &pr.head_branch,
                            &new,
                            default_branch.as_deref(),
                        )
                }) =>
            {
                self.branch_checks.remove(thread_id);
                BranchRead::Done
            }
            (Some(old), Some(new)) => {
                let reused = self.reused_branches.contains_key(thread_id);
                let same_head = pull_request.filter(|pr| pr.head_branch == old);
                let matching = (!reused).then_some(same_head).flatten();
                if is_return_target(same_head, &old, &new, default_branch.as_deref()) {
                    if let Some(pr) = matching
                        && pr.state.is_finished()
                    {
                        if old_deleted {
                            self.commit_branch_cleared(thread_id);
                        }
                        return BranchRead::Done;
                    }
                    if let Some((forge, repository)) = self.pull_request_target_of(thread_id) {
                        if self.pull_requests.is_backing_off(
                            thread_id,
                            repository.forge,
                            Instant::now(),
                        ) {
                            if old_deleted || active_turn {
                                return BranchRead::Done;
                            }
                            self.commit_branch_read(thread_id, branch);
                            return BranchRead::Done;
                        }
                        if self
                            .branch_checks
                            .get(thread_id)
                            .is_some_and(|(o, n, _)| o == &old && n == &new)
                        {
                            return BranchRead::Done;
                        }
                        self.next_branch_check += 1;
                        let generation = self.next_branch_check;
                        self.branch_checks
                            .insert(thread_id.to_owned(), (old.clone(), new.clone(), generation));
                        return BranchRead::CheckPullRequest(BranchPullRequestCheck {
                            old,
                            new,
                            generation,
                            number: matching.map(|pr| pr.number),
                            default_branch,
                            forge,
                            repository,
                        });
                    }
                }
                self.commit_branch_read(thread_id, branch);
                BranchRead::Done
            }
            _ => {
                self.commit_branch_read(thread_id, branch);
                BranchRead::Done
            }
        }
    }

    /// Applies the outcome of checking a pull request off the lock during [`read_branches`].
    pub(crate) fn finish_branch_pull_request_check(
        &mut self,
        thread_id: &str,
        cwd: &str,
        check: BranchPullRequestCheck,
        old_deleted: bool,
        current_branch: Option<String>,
        result: Result<Option<hoshi_core::PullRequest>, hoshi_forge::ForgeError>,
    ) -> bool {
        let key = (check.old.clone(), check.new.clone(), check.generation);
        let active = self.branch_checks.get(thread_id) == Some(&key);
        if active {
            self.branch_checks.remove(thread_id);
        }
        if self.model.thread_cwd(thread_id) != Some(cwd) {
            return false;
        }
        let repo_matches = self
            .model
            .thread(thread_id)
            .and_then(|thread| thread.project_id.as_deref())
            .and_then(|project| self.repositories.get(project))
            .is_some_and(|repo| pull_request_link::same_repository(repo, &check.repository));
        if !active
            || !repo_matches
            || self.pull_request_links.contains_key(thread_id)
            || self.thread_ops.contains_key(thread_id)
            || self.folder_ops.contains(&git::normalize(cwd))
        {
            return true;
        }
        let Some(thread) = self.model.thread(thread_id) else {
            return true;
        };
        if thread.worktree_path.is_some()
            || thread.worktree_released
            || thread.branch.as_deref() != Some(check.old.as_str())
        {
            return true;
        }
        let active_turn = thread.active_turn_id.is_some();
        let stale_reused = self.reused_branches.get(thread_id).copied();
        match result {
            Ok(Some(pull_request))
                if pull_request.state.is_finished()
                    && stale_reused != Some(pull_request.number)
                    && pull_request.head_branch == check.old
                    && is_return_target(
                        Some(&pull_request),
                        &check.old,
                        &check.new,
                        check.default_branch.as_deref(),
                    ) =>
            {
                let job = PullRequestJob {
                    thread_id: thread_id.to_owned(),
                    source: crate::PullRequestSource::Branch(check.old),
                    repository: check.repository,
                    forge: check.forge,
                };
                self.record_pull_request(&job, Ok(Some(pull_request)));
                if old_deleted {
                    self.commit_branch_cleared(thread_id);
                }
            }
            Err(error) => {
                let now = Instant::now();
                let transient = !matches!(error, hoshi_forge::ForgeError::NotFound);
                self.pull_requests
                    .note_error(thread_id, check.repository.forge, &error, now);
                if transient && (old_deleted || active_turn) {
                    if !self.pull_requests.is_paused(check.repository.forge, now) {
                        self.wake_sync();
                    }
                } else {
                    return self.apply_observed_branch_change(
                        thread_id,
                        &check.old,
                        &check.new,
                        current_branch,
                    );
                }
            }
            _ => {
                return self.apply_observed_branch_change(
                    thread_id,
                    &check.old,
                    &check.new,
                    current_branch,
                );
            }
        }
        true
    }

    fn apply_observed_branch_change(
        &mut self,
        thread_id: &str,
        old: &str,
        expected_new: &str,
        current_branch: Option<String>,
    ) -> bool {
        if current_branch.as_deref() == Some(expected_new) {
            self.commit_branch_read(thread_id, Some(expected_new.to_owned()));
            true
        } else {
            // Back on `old`: no change needed. Moved elsewhere: retry with the latest checkout.
            current_branch.as_deref() == Some(old)
        }
    }

    /// Root thread whose deleted branch should be reconciled after `sync_pull_requests` answered.
    /// Returns `(root, head, replace_with_root_branch)`.
    pub(crate) fn deleted_root_branch_after_sync(
        &self,
        thread_id: &str,
        queried_branch: &str,
        confirmed_none: bool,
    ) -> Option<(String, String, Option<String>)> {
        let thread = self.model.thread(thread_id)?;
        if thread.worktree_path.is_some() || thread.worktree_released {
            return None;
        }
        let head = thread.branch.as_deref()?;
        if head != queried_branch {
            return None;
        }
        let project_id = thread.project_id.as_deref()?;
        let root_branch = self.root_branches.get(project_id)?.as_deref()?;
        if root_branch == head {
            return None;
        }
        let root = self.model.project(project_id)?.workspace_root.clone();
        if self.reused_branches.contains_key(thread_id)
            || self.pending_wakes.contains_key(thread_id)
        {
            return None;
        }
        if let Some(pr) = self.pull_requests.get(thread_id) {
            if pr.state.is_finished() && pr.head_branch == head {
                return Some((root, head.to_owned(), None));
            }
            return None;
        }
        confirmed_none.then(|| (root, head.to_owned(), Some(root_branch.to_owned())))
    }

    pub(crate) fn commit_branch_read(&mut self, thread_id: &str, branch: Option<String>) {
        self.branch_checks.remove(thread_id);
        let was_none = self
            .model
            .thread(thread_id)
            .is_some_and(|thread| thread.branch.is_none());
        let reused_finished = was_none
            .then(|| {
                let new = branch.as_deref()?;
                self.pull_requests
                    .get(thread_id)
                    .filter(|pr| pr.state.is_finished() && pr.head_branch == new)
                    .map(|pr| pr.number)
            })
            .flatten();
        let events = record_branch(&self.model, thread_id, branch);
        if !events.is_empty() {
            if let Some(number) = reused_finished {
                self.reused_branches.insert(thread_id.to_owned(), number);
            } else {
                self.reused_branches.remove(thread_id);
            }
            self.pull_requests.check_soon(thread_id);
            self.wake_sync();
        }
        if let Err(error) = self.commit(&events, &now()) {
            eprintln!("hoshi: failed to record a branch: {error}");
        }
    }

    pub(crate) fn commit_branch_cleared(&mut self, thread_id: &str) {
        self.branch_checks.remove(thread_id);
        self.reused_branches.remove(thread_id);
        if !self.pull_request_links.contains_key(thread_id) {
            self.stop_watching(thread_id);
        }
        let events = record_branch(&self.model, thread_id, None);
        if let Err(error) = self.commit(&events, &now()) {
            eprintln!("hoshi: failed to record a branch: {error}");
        }
    }

    pub(crate) fn worktree_check(
        &self,
        thread_id: &str,
        turn_id: &str,
        workspace: TurnWorkspace,
    ) -> WorktreeCheck {
        let claimed = self
            .model
            .threads()
            .filter(|thread| thread.id != thread_id)
            .filter_map(|thread| thread.worktree_path.clone())
            .collect();
        let cwd_before = self.model.thread_cwd(thread_id).map(git::normalize);
        WorktreeCheck {
            turn_id: turn_id.to_owned(),
            workspace,
            claimed,
            cwd_before,
        }
    }

    pub(crate) fn can_attach_discovered_worktree(
        &self,
        thread_id: &str,
        check: &WorktreeCheck,
        path: &str,
    ) -> bool {
        let Some(thread) = self.model.thread(thread_id) else {
            return false;
        };
        if self.session_moves.contains_key(thread_id) {
            return false;
        }
        if let Some(before) = check.cwd_before.as_deref()
            && self
                .model
                .thread_cwd(thread_id)
                .map(git::normalize)
                .as_deref()
                != Some(before)
        {
            return false;
        }
        match self.turns.get(thread_id) {
            Some(turn) => {
                if turn.id != check.turn_id
                    || turn
                        .workspace
                        .as_ref()
                        .is_some_and(|workspace| workspace.moved)
                {
                    return false;
                }
            }
            None => {
                if thread.active_turn_id.is_some() {
                    return false;
                }
            }
        }
        let target = git::normalize(path);
        !self.model.threads().any(|other| {
            other.id != thread_id
                && other
                    .worktree_path
                    .as_deref()
                    .is_some_and(|claimed| git::normalize(claimed) == target)
        })
    }

    pub(crate) fn finish_pending_worktree_check(&mut self, thread_id: &str, turn_id: &str) {
        let matches = self
            .pending_worktree_checks
            .get(thread_id)
            .is_some_and(|pending| pending.turn_id == turn_id);
        if !matches {
            return;
        }
        let Some(pending) = self.pending_worktree_checks.remove(thread_id) else {
            return;
        };
        for command in pending.held {
            if let Err(error) = self.run_command(command) {
                eprintln!("hoshi: failed to run held command after worktree check: {error}");
            }
        }
        self.send_after_compaction(thread_id);
        self.start_next_queued(thread_id);
        self.deliver_pending_wakes(thread_id);
        if pending.compacts_when_idle {
            self.schedule_idle_compaction(thread_id);
        }
    }
}
