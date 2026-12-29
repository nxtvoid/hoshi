use crate::*;
use hoshi_core::record_pull_request_watch;

const ORIGIN_FAILURE_BACKOFF: Duration = Duration::from_secs(5);
/// How many times in a row `origin` is read again because its config changed meanwhile.
pub(crate) const ORIGIN_TRIES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConfigStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn config_stamp(path: &Path) -> Option<ConfigStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&metadata);
    Some(ConfigStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

/// The `.git` that says which repository `root` is in. A folder counts once it has all git asks
/// of it: until then, as while `git init` fills it, git goes by the one around it.
fn nearest_git_marker(root: &str) -> Option<PathBuf> {
    Path::new(root).ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        let is_repository = || {
            let common_dir = std::fs::read_to_string(dot_git.join("commondir"))
                .map(|common_dir| dot_git.join(common_dir.trim_end_matches(['\r', '\n'])))
                .unwrap_or_else(|_| dot_git.clone());
            dot_git.join("HEAD").symlink_metadata().is_ok()
                && common_dir.join("objects").is_dir()
                && common_dir.join("refs").is_dir()
        };
        (dot_git.is_file() || is_repository()).then_some(dot_git)
    })
}

fn nearest_git_config(root: &str) -> Option<PathBuf> {
    Path::new(root).ancestors().find_map(|dir| {
        let config = dir.join(".git").join("config");
        config.is_file().then_some(config)
    })
}

#[derive(Clone, Debug)]
pub(crate) struct OriginFailure {
    marker: Option<PathBuf>,
    config: Option<PathBuf>,
    stamp: Option<ConfigStamp>,
    /// `None` when the config kept changing while it was read, so the next read needn't wait.
    failed_at: Option<Instant>,
}

impl OriginFailure {
    pub(crate) fn for_root(root: &str, known_config: Option<PathBuf>) -> Self {
        let config = known_config
            .filter(|path| path.is_file())
            .or_else(|| nearest_git_config(root));
        let stamp = config.as_deref().and_then(config_stamp);
        Self {
            marker: nearest_git_marker(root),
            config,
            stamp,
            failed_at: Some(Instant::now()),
        }
    }

    /// `origin` couldn't be read, as its config changed during each try.
    pub(crate) fn unsettled() -> Self {
        Self {
            marker: None,
            config: None,
            stamp: None,
            failed_at: None,
        }
    }

    pub(crate) fn is_active(&self, root: &str) -> bool {
        if self
            .failed_at
            .is_none_or(|at| at.elapsed() >= ORIGIN_FAILURE_BACKOFF)
            || nearest_git_marker(root) != self.marker
        {
            return false;
        }
        match (&self.config, self.stamp) {
            (Some(config), Some(stamp)) => config_stamp(config) == Some(stamp),
            (Some(_), None) => false,
            (None, _) => nearest_git_config(root).is_none(),
        }
    }

    #[cfg(test)]
    pub(crate) fn expired(root: &str, known_config: Option<PathBuf>) -> Self {
        let mut failure = Self::for_root(root, known_config);
        failure.failed_at = Some(Instant::now() - ORIGIN_FAILURE_BACKOFF - Duration::from_secs(1));
        failure
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OriginRecord {
    Ignored,
    Fresh,
    Stale,
    /// One that started later was recorded first.
    Superseded,
    Updated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OriginRead {
    pub(crate) config: Option<PathBuf>,
    stamp: Option<ConfigStamp>,
    marker: Option<PathBuf>,
    /// See [`git::config_files`].
    others: Vec<(PathBuf, Option<ConfigStamp>)>,
    url: Option<String>,
}

impl OriginRead {
    /// Whether nothing `origin` comes from changed. The files outside the repository may be on
    /// a slow drive, so never under the `State` lock: see [`Self::looks_fresh`].
    pub(crate) fn is_fresh(&self, root: &str) -> bool {
        self.looks_fresh(root)
            && self
                .others
                .iter()
                .all(|(path, stamp)| config_stamp(path) == *stamp)
    }

    /// Whether the project's repository and its own config are as they were.
    fn looks_fresh(&self, root: &str) -> bool {
        nearest_git_marker(root) == self.marker
            && match (&self.config, self.stamp) {
                (Some(config), Some(stamp)) => config_stamp(config) == Some(stamp),
                (Some(_), None) => false,
                (None, _) => self.marker.is_none(),
            }
    }
}

/// Reads the project's `origin` and stamps the config it comes from beforehand so a concurrent
/// edit invalidates the stamp instead of hiding behind a fresh one.
pub(crate) fn read_origin_snapshot(root: &str) -> Option<OriginRead> {
    let marker = nearest_git_marker(root);
    let Some(layout) = git::read_layout(root).ok()? else {
        return Some(OriginRead {
            config: None,
            stamp: None,
            marker,
            others: Vec::new(),
            url: None,
        });
    };
    let config = layout.common_dir.join("config");
    let stamp = config_stamp(&config)?;
    let others = git::config_files(root, &layout)
        .ok()?
        .into_iter()
        .chain(marker.clone().filter(|marker| marker.is_file()))
        .map(|path| {
            let stamp = config_stamp(&path);
            (path, stamp)
        })
        .collect();
    let url = git::read_origin_url(root).ok()?;
    Some(OriginRead {
        config: Some(config),
        stamp: Some(stamp),
        marker,
        others,
        url,
    })
}

/// Reads `origin` with `read` until its config stays as it was meanwhile.
pub(crate) fn read_settled_origin(
    root: &str,
    known_config: Option<PathBuf>,
    read: impl Fn(&str) -> Option<OriginRead>,
) -> Result<OriginRead, OriginFailure> {
    for _ in 0..ORIGIN_TRIES {
        match read(root) {
            Some(read) if read.is_fresh(root) => return Ok(read),
            Some(_) => {}
            None => return Err(OriginFailure::for_root(root, known_config)),
        }
    }
    Err(OriginFailure::unsettled())
}

impl State {
    /// See [`Engine::pull_request_detail`]; also the pull request's page.
    pub(crate) fn pull_request_detail(
        &mut self,
        thread_id: &str,
    ) -> Option<(String, PullRequestDetail)> {
        let pr = self.pull_requests.get(thread_id)?;
        let url = pr.url.clone();
        let version = Version::of_detail(pr);
        let (detail, read) = self
            .pull_request_cache
            .detail(thread_id, &version, Instant::now());
        if read {
            read_detail(
                self.this.clone(),
                thread_id.to_owned(),
                version,
                self.pull_request_cache.identity(thread_id),
            );
        }
        detail.map(|detail| (url, detail))
    }

    /// Tells the UI what a thread's pull request detail shows now, when there is one.
    pub(crate) fn show_pull_request_detail(
        &self,
        thread_id: &str,
        detail: Option<PullRequestDetail>,
    ) {
        if let Some(detail) = detail {
            (self.notify)(Notification::PullRequestDetail(ThreadPullRequestDetail {
                thread_id: thread_id.to_owned(),
                detail: Some(detail),
            }));
        }
    }

    pub(crate) fn wake_sync(&self) {
        if let Some(wake) = &self.sync_wake {
            let _ = wake.send(());
        }
    }

    pub(crate) fn next_origin_generation(&mut self) -> u64 {
        self.next_origin_read += 1;
        self.next_origin_read
    }

    /// Whether `origin` is to be read again, as far as can be told under the lock.
    pub(crate) fn origin_is_stale(&self, thread_id: &str) -> bool {
        let Some(project) = self
            .model
            .thread(thread_id)
            .and_then(|thread| thread.project_id.as_deref())
        else {
            return false;
        };
        let Some(root) = self
            .model
            .project(project)
            .map(|project| project.workspace_root.as_str())
        else {
            return false;
        };
        self.origin_failures.contains_key(project)
            || !self
                .origins_read
                .get(project)
                .is_some_and(|existing| existing.looks_fresh(root))
    }

    /// Reads the `origin` of the thread's project when it has not been read yet or its git
    /// config changed since, so turns and forge tools agree on its forge.
    #[cfg(test)]
    pub(crate) fn read_origin(&mut self, thread_id: &str) {
        let Some(project) = self
            .model
            .thread(thread_id)
            .and_then(|thread| thread.project_id.clone())
        else {
            return;
        };
        self.read_project_origin(&project);
    }

    /// Under the lock, so only where an answer can't wait for [`refresh_project_origin`].
    pub(crate) fn read_project_origin(&mut self, project: &str) {
        let Some(root) = self
            .model
            .project(project)
            .map(|project| project.workspace_root.clone())
        else {
            return;
        };
        let existing = self.origins_read.get(project);
        let blocked = match self.origin_failures.get(project) {
            Some(failure) => failure.is_active(&root),
            None => existing.is_some_and(|existing| existing.is_fresh(&root)),
        };
        if blocked {
            return;
        }
        let known_config = existing.and_then(|existing| existing.config.clone());
        let generation = self.next_origin_generation();
        match read_settled_origin(&root, known_config, read_origin_snapshot) {
            Ok(read) => {
                self.record_origin_read(project, generation, read);
            }
            Err(failure) => self.record_origin_failure(project, generation, failure),
        }
    }

    pub(crate) fn has_origin_failure_for_thread(&self, thread_id: &str) -> bool {
        self.model
            .thread(thread_id)
            .and_then(|thread| thread.project_id.as_deref())
            .is_some_and(|project| self.origin_failures.contains_key(project))
    }

    pub(crate) fn record_origin_failure(
        &mut self,
        project: &str,
        generation: u64,
        failure: OriginFailure,
    ) {
        if self.model.project(project).is_none() {
            return;
        }
        if self
            .origin_generations
            .get(project)
            .is_some_and(|&recorded| recorded > generation)
        {
            return;
        }
        self.origin_generations
            .insert(project.to_owned(), generation);
        self.origin_failures.insert(project.to_owned(), failure);
    }

    pub(crate) fn finish_pending_origin_wake(&mut self, thread_id: &str) {
        if let Some(count) = self.pending_origin_wakes.get_mut(thread_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.pending_origin_wakes.remove(thread_id);
            }
        }
    }

    pub(crate) fn record_origin_read(
        &mut self,
        project: &str,
        generation: u64,
        read: OriginRead,
    ) -> OriginRecord {
        let Some(root) = self
            .model
            .project(project)
            .map(|project| project.workspace_root.clone())
        else {
            return OriginRecord::Ignored;
        };
        if self
            .origin_generations
            .get(project)
            .is_some_and(|&recorded| recorded > generation)
        {
            let same = !self.origin_failures.contains_key(project)
                && self.origins_read.get(project) == Some(&read);
            return if same {
                OriginRecord::Fresh
            } else {
                OriginRecord::Superseded
            };
        }
        if !read.looks_fresh(&root) {
            return OriginRecord::Stale;
        }
        self.origin_generations
            .insert(project.to_owned(), generation);
        let has_failure = self.origin_failures.remove(project).is_some();
        self.follow_git_dir(project, read.config.as_deref().and_then(Path::parent));
        if !has_failure && self.origins_read.get(project) == Some(&read) {
            return OriginRecord::Fresh;
        }
        let previous = self.origins_read.insert(project.to_owned(), read.clone());
        let restored_threads: Vec<String> = self
            .model
            .threads()
            .filter(|thread| thread.project_id.as_deref() == Some(project))
            .map(|thread| thread.id.clone())
            .filter(|id| self.restored_pull_requests.remove(id))
            .collect();
        let new_repo = read.url.as_deref().and_then(parse_remote);
        if let Some(repository) = new_repo {
            if self.set_repository(project, repository) {
                self.check_project_pull_requests(project);
            }
        } else if previous.as_ref().is_some_and(|old| old.url != read.url) {
            self.clear_repository(project);
        } else if previous.is_none()
            && !self.repositories.contains_key(project)
            && !restored_threads.is_empty()
        {
            self.invalidate_threads(
                restored_threads
                    .into_iter()
                    .filter_map(|id| {
                        let watching = self.model.thread(&id)?.watching_pull_request;
                        Some((id, watching))
                    })
                    .collect(),
                None,
            );
        }
        if has_failure {
            self.deliver_project_wakes(project);
        }
        OriginRecord::Updated
    }

    /// Has the watcher follow `git_dir` for the project, and no other.
    fn follow_git_dir(&self, project: &str, git_dir: Option<&Path>) {
        let Some(watcher) = &self.watcher else {
            return;
        };
        let watched = watcher.watched_dir(project);
        if watched.is_some() && watched.as_deref() != git_dir {
            watcher.unwatch(project);
        }
        if let Some(git_dir) = git_dir
            && !(watched.as_deref() == Some(git_dir) && watcher.is_watching(project))
        {
            watch_project_dir(self.this.clone(), project.to_owned(), git_dir.to_owned());
        }
    }

    /// Whether the project's `origin` was last read from the config in `git_dir`.
    pub(crate) fn reads_origin_in(&self, project: &str, git_dir: &Path) -> bool {
        self.origins_read
            .get(project)
            .and_then(|read| read.config.as_deref()?.parent())
            == Some(git_dir)
    }

    fn check_project_pull_requests(&mut self, project: &str) {
        let mut any = false;
        for thread in self
            .model
            .threads()
            .filter(|thread| thread.project_id.as_deref() == Some(project))
        {
            self.pull_requests.check_soon(&thread.id);
            any = true;
        }
        if any {
            self.wake_sync();
        }
    }

    pub(crate) fn set_repository(&mut self, project: &str, repository: RepositoryRef) -> bool {
        let previous = self.repositories.insert(project.into(), repository.clone());
        if previous
            .as_ref()
            .is_some_and(|old| pull_request_link::same_repository(old, &repository))
        {
            return false;
        }
        if let Some(previous) = &previous {
            self.remember_agents_repository(project, previous);
        }
        self.invalidate_repository_threads(project, previous.is_some(), Some(&repository));
        if previous.is_none() {
            let matching_links: Vec<String> = self
                .model
                .threads()
                .filter(|thread| thread.project_id.as_deref() == Some(project))
                .filter(|thread| {
                    self.pull_request_links.contains_key(&thread.id)
                        && self.link_matches(&thread.id, &repository)
                })
                .map(|thread| thread.id.clone())
                .collect();
            for id in matching_links {
                self.pull_request_cache.forget(&id);
                (self.notify)(Notification::PullRequestDetailCleared(id));
            }
        }
        self.deliver_project_wakes(project);
        true
    }

    /// Hands over the pull request news that waited for `project`'s `origin`.
    fn deliver_project_wakes(&mut self, project: &str) {
        let waiting: Vec<String> = self
            .pending_wakes
            .keys()
            .filter(|id| self.project_of(id) == Some(project))
            .cloned()
            .collect();
        for id in waiting {
            self.deliver_pending_wakes(&id);
        }
    }

    /// Hands over the news that waits in any thread, such as some that couldn't be recorded.
    pub(crate) fn deliver_all_pending_wakes(&mut self) {
        let waiting: Vec<String> = self.pending_wakes.keys().cloned().collect();
        for id in waiting {
            self.deliver_pending_wakes(&id);
        }
    }

    fn project_of(&self, thread_id: &str) -> Option<&str> {
        self.model.thread(thread_id)?.project_id.as_deref()
    }

    /// The projects whose `origin` the sync loop makes sure it knows: those with pull requests
    /// to read, watched ones and news to deliver.
    pub(crate) fn projects_to_sync(&self) -> HashSet<String> {
        let now = Instant::now();
        self.model
            .threads()
            .filter(|thread| {
                thread.watching_pull_request
                    || self.pending_wakes.contains_key(&thread.id)
                    || self.due_pull_request_job(thread, now).is_some()
            })
            .filter_map(|thread| thread.project_id.clone())
            .collect()
    }

    pub(crate) fn clear_repository(&mut self, project: &str) -> bool {
        let removed = self.repositories.remove(project);
        if let Some(removed) = &removed {
            self.remember_agents_repository(project, removed);
        }
        self.invalidate_repository_threads(project, true, None);
        removed.is_some()
    }

    /// Notes that the agents of `project` knew `repository` before `origin` moved.
    fn remember_agents_repository(&mut self, project: &str, repository: &RepositoryRef) {
        let threads: Vec<String> = self
            .model
            .threads()
            .filter(|thread| thread.project_id.as_deref() == Some(project))
            .map(|thread| thread.id.clone())
            .collect();
        for id in threads {
            self.remember_agent_repository(&id, repository);
        }
    }

    fn invalidate_repository_threads(
        &mut self,
        project: &str,
        had_previous: bool,
        repository: Option<&RepositoryRef>,
    ) {
        let expected_watch_repo = repository.map(pull_request_watch::repository_key);
        let affected = self
            .model
            .threads()
            .filter(|thread| thread.project_id.as_deref() == Some(project))
            .filter(|thread| {
                had_previous
                    || repository.is_some_and(|repository| {
                        match self.pull_requests.get(&thread.id) {
                            Some(pr) => parse_pull_request_url(&pr.url).is_some_and(|(repo, _)| {
                                !pull_request_link::same_repository(&repo, repository)
                            }),
                            None => self.watches.get(&thread.id).is_some_and(|watch| {
                                watch.repository.as_deref() != expected_watch_repo.as_deref()
                            }),
                        }
                    })
            })
            .map(|thread| (thread.id.clone(), thread.watching_pull_request))
            .collect::<Vec<_>>();
        self.invalidate_threads(affected, repository);
    }

    /// Drops what threads kept of the previous repository. An explicit link stays, and with it
    /// its watch: nothing is read for it until `origin` is back on its repository.
    fn invalidate_threads(
        &mut self,
        affected: Vec<(String, bool)>,
        repository: Option<&RepositoryRef>,
    ) {
        for (id, watching) in affected {
            self.link_requests.remove(&id);
            self.branch_checks.remove(&id);
            self.pull_request_cache.forget(&id);
            self.reused_branches.remove(&id);
            self.watch_reads.remove(&id);
            if let Some((known, _)) = self
                .pull_requests
                .get(&id)
                .and_then(|pr| parse_pull_request_url(&pr.url))
            {
                self.remember_agent_repository(&id, &known);
            }
            self.forget_saved_detail(&id);
            if self.pull_request_links.contains_key(&id) {
                (self.notify)(Notification::PullRequestDetailCleared(id.clone()));
                if repository.is_some() {
                    self.pull_requests.check_soon(&id);
                }
                continue;
            }
            self.pending_wakes.remove(&id);
            let had_watch = self.watches.remove(&id).is_some();
            let cached = self.pull_requests.get(&id).is_some();
            let ended = if watching {
                record_pull_request_watch(&self.model, &id, false)
            } else {
                Vec::new()
            };
            let cleared = PullRequestWrite::Link {
                thread_id: &id,
                pr: None,
            };
            if (cached || had_watch || watching)
                && let Err(error) = self.commit_with(&ended, &now(), Some(cleared))
            {
                eprintln!("hoshi: failed to clear previous repository state: {error}");
            }
            if cached {
                self.pull_requests.forget(&id);
                (self.notify)(Notification::PullRequest(ThreadPullRequest {
                    thread_id: id,
                    pull_request: None,
                }));
            } else {
                self.pull_requests.forget(&id);
            }
        }
    }

    fn forget_saved_detail(&self, thread_id: &str) {
        if let Err(error) = self.store.forget_pull_request_detail(thread_id) {
            eprintln!("hoshi: failed to clear a saved pull request detail: {error}");
        }
    }

    /// Whether the thread shows the pull request at `url` and `origin` is on its repository.
    pub(crate) fn pull_request_is_current(&self, thread_id: &str, url: &str) -> bool {
        self.pull_requests
            .get(thread_id)
            .is_some_and(|pr| pr.url == url)
            && self
                .project_of(thread_id)
                .is_some_and(|project| self.repositories.contains_key(project))
            && !self.has_origin_failure_for_thread(thread_id)
            && !self.link_is_elsewhere(thread_id)
    }

    /// Whether the thread's explicit link is to a repository `origin` isn't on now.
    pub(crate) fn link_is_elsewhere(&self, thread_id: &str) -> bool {
        self.pull_request_links.contains_key(thread_id)
            && self
                .model
                .thread(thread_id)
                .and_then(|thread| self.repositories.get(thread.project_id.as_ref()?))
                .is_none_or(|repository| !self.link_matches(thread_id, repository))
    }

    fn link_matches(&self, id: &str, repository: &RepositoryRef) -> bool {
        self.pull_request_links.get(id).is_none_or(|number| {
            self.pull_requests
                .get(id)
                .and_then(|pr| parse_pull_request_url(&pr.url))
                .is_some_and(|(repo, n)| {
                    pull_request_link::same_repository(&repo, repository) && n == *number
                })
        })
    }

    pub(crate) fn pull_request_target_of(
        &self,
        thread_id: &str,
    ) -> Option<(Arc<dyn Forge>, RepositoryRef)> {
        let (forge, repository) = self.project_forge(thread_id)?;
        self.link_matches(thread_id, &repository)
            .then_some((forge, repository))
    }

    pub(crate) fn project_forge(&self, thread_id: &str) -> Option<(Arc<dyn Forge>, RepositoryRef)> {
        let thread = self.model.thread(thread_id)?;
        let repository = self.repositories.get(thread.project_id.as_ref()?)?.clone();
        let forge = self.forges.get(&repository.forge)?.clone();
        Some((forge, repository))
    }

    pub(crate) fn due_pull_request_jobs(&self) -> Vec<(PullRequestJob, u64)> {
        let now = Instant::now();
        self.model
            .threads()
            .filter_map(|thread| {
                let job = self.due_pull_request_job(thread, now)?;
                Some((job, self.pull_requests.revision(&thread.id)))
            })
            .collect()
    }

    /// The read of the thread's pull request that is due, if any. An archived thread has one
    /// while its pull request is open, or the news that it isn't is still to be told.
    fn due_pull_request_job(
        &self,
        thread: &hoshi_core::Thread,
        now: Instant,
    ) -> Option<PullRequestJob> {
        let read = !thread.archived
            || thread.watching_pull_request
            || self.pull_requests.has_open(&thread.id);
        let repository = self.repositories.get(thread.project_id.as_ref()?)?;
        if !read || !self.pull_requests.is_due(&thread.id, repository.forge, now) {
            return None;
        }
        let forge = self.forges.get(&repository.forge)?.clone();
        let source = match self.pull_request_links.get(&thread.id) {
            Some(number) if self.link_matches(&thread.id, repository) => {
                PullRequestSource::Linked(*number)
            }
            Some(_) => return None,
            None => PullRequestSource::Branch(thread.branch.clone()?),
        };
        Some(PullRequestJob {
            source,
            thread_id: thread.id.clone(),
            repository: repository.clone(),
            forge,
        })
    }

    pub(crate) fn apply_pull_request_sync(
        &mut self,
        job: &PullRequestJob,
        revision: u64,
        result: Result<Option<hoshi_core::PullRequest>, hoshi_forge::ForgeError>,
    ) -> Option<u64> {
        if self.pull_requests.revision(&job.thread_id) != revision {
            return None;
        }
        self.record_pull_request(job, result);
        let current = self.pull_requests.revision(&job.thread_id);
        (current != revision).then_some(current)
    }

    pub(crate) fn current_pull_request_job(&self, job: &PullRequestJob) -> bool {
        self.model
            .thread(&job.thread_id)
            .filter(|thread| {
                thread
                    .project_id
                    .as_ref()
                    .and_then(|id| self.repositories.get(id))
                    .is_some_and(|repo| pull_request_link::same_repository(repo, &job.repository))
            })
            .is_some_and(|thread| match &job.source {
                PullRequestSource::Linked(number) => {
                    self.pull_request_links.get(&thread.id) == Some(number)
                        && self.link_matches(&thread.id, &job.repository)
                }
                PullRequestSource::Branch(branch) => {
                    !self.pull_request_links.contains_key(&thread.id)
                        && thread.branch.as_ref() == Some(branch)
                }
            })
    }

    pub(crate) fn record_pull_request(
        &mut self,
        job: &PullRequestJob,
        result: Result<Option<hoshi_core::PullRequest>, hoshi_forge::ForgeError>,
    ) {
        let Some(thread) = self.model.thread(&job.thread_id) else {
            return;
        };
        // The branch moved while the forge answered; the next read covers the new one.
        if !self.current_pull_request_job(job) {
            return;
        }
        let working = thread.status == ThreadStatus::Working || thread.watching_pull_request;
        let stale_reused = self.reused_branches.get(&job.thread_id).copied();
        let is_stale_reused = stale_reused.is_some_and(|number| {
            matches!(
                &result,
                Ok(Some(pr)) if pr.number == number && pr.state.is_finished()
            )
        });
        if result.is_ok() && !is_stale_reused {
            self.reused_branches.remove(&job.thread_id);
        }
        let previous = self
            .pull_requests
            .get(&job.thread_id)
            .map(|pr| pr.url.clone());
        let changed = self.pull_requests.record(
            &job.thread_id,
            job.repository.forge,
            result,
            working,
            Instant::now(),
            Utc::now(),
        );
        let Some(pull_request) = changed else {
            return;
        };
        let update = ThreadPullRequest {
            thread_id: job.thread_id.clone(),
            pull_request,
        };
        if previous.as_ref() != update.pull_request.as_ref().map(|pr| &pr.url) {
            if previous.is_some() && update.pull_request.is_some() {
                self.pending_wakes.remove(&job.thread_id);
            } else if let Some(pr) = &update.pull_request
                && let Some(waiting) = self.pending_wakes.get_mut(&job.thread_id)
            {
                waiting.retain(|wake| wake.update.number == pr.number);
                if waiting.is_empty() {
                    self.pending_wakes.remove(&job.thread_id);
                }
            }
            self.pull_request_cache.forget(&job.thread_id);
            self.forget_saved_detail(&job.thread_id);
        }
        let saved = match (&job.source, &update.pull_request) {
            (PullRequestSource::Linked(_), Some(pr)) => {
                self.store.link_pull_request(&job.thread_id, pr)
            }
            _ => self.store.save_pull_request(&update),
        };
        if let Err(error) = saved {
            eprintln!("hoshi: failed to cache a pull request: {error}");
        }
        (self.notify)(Notification::PullRequest(update));
    }
}
