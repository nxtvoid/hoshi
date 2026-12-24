use crate::*;

impl State {
    /// See [`Engine::pull_request_detail`]; also the pull request's page.
    pub(crate) fn pull_request_detail(
        &mut self,
        thread_id: &str,
    ) -> Option<(String, PullRequestDetail)> {
        let pr = self.pull_requests.get(thread_id)?;
        let url = pr.url.clone();
        let version = Version::of(pr);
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

    /// Reads the `origin` of the thread's project now when the read at start has not come to
    /// it yet, so the instructions of the turns its process runs agree on its forge.
    pub(crate) fn read_origin(&mut self, thread_id: &str) {
        let Some(project) = self
            .model
            .thread(thread_id)
            .and_then(|thread| thread.project_id.clone())
            .filter(|project| !self.origins_read.contains(project))
        else {
            return;
        };
        let Some(root) = self
            .model
            .project(&project)
            .map(|project| project.workspace_root.clone())
        else {
            return;
        };
        if let Some(repository) = git::origin_url(&root).and_then(|url| parse_remote(&url)) {
            self.set_repository(&project, repository);
        }
        self.origins_read.insert(project);
    }

    pub(crate) fn set_repository(&mut self, project: &str, repository: RepositoryRef) {
        let previous = self.repositories.insert(project.into(), repository.clone());
        if previous
            .as_ref()
            .is_some_and(|old| pull_request_link::same_repository(old, &repository))
        {
            return;
        }
        let affected = self
            .model
            .threads()
            .filter(|thread| thread.project_id.as_deref() == Some(project))
            .filter(|thread| {
                previous.is_some()
                    || self.pull_requests.get(&thread.id).is_some_and(|pr| {
                        parse_pull_request_url(&pr.url).is_some_and(|(repo, _)| {
                            !pull_request_link::same_repository(&repo, &repository)
                        })
                    })
            })
            .map(|thread| (thread.id.clone(), thread.watching_pull_request))
            .collect::<Vec<_>>();
        for (id, watching) in affected {
            self.link_requests.remove(&id);
            self.pull_request_cache.forget(&id);
            self.pending_wakes.remove(&id);
            self.reused_branches.remove(&id);
            if watching {
                self.stop_watching(&id);
            }
            let had_watch = self.watches.remove(&id).is_some();
            self.watch_reads.remove(&id);
            let linked = self.pull_request_links.contains_key(&id);
            let cached = self.pull_requests.get(&id);
            if (cached.is_some() || (had_watch && !linked))
                && let Err(error) = self
                    .store
                    .replace_pull_request_link(&id, cached.filter(|_| linked))
            {
                eprintln!("hoshi: failed to clear previous repository state: {error}");
            }
            if linked {
                self.pull_requests.check_soon(&id);
            } else if cached.is_some() {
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
            .filter(|thread| !thread.archived || self.pull_requests.has_open(&thread.id))
            .filter_map(|thread| {
                let repository = self.repositories.get(thread.project_id.as_ref()?)?;
                if !self.pull_requests.is_due(&thread.id, repository.forge, now) {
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
                let job = PullRequestJob {
                    source,
                    thread_id: thread.id.clone(),
                    repository: repository.clone(),
                    forge,
                };
                Some((job, self.pull_requests.revision(&thread.id)))
            })
            .collect()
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
