use crate::*;
use hoshi_core::record_pull_request_watch;
use serde_json::{Value, json};

pub(crate) fn same_repository(a: &RepositoryRef, b: &RepositoryRef) -> bool {
    a.forge == b.forge
        && a.host.eq_ignore_ascii_case(&b.host)
        && a.owner.eq_ignore_ascii_case(&b.owner)
        && a.name.eq_ignore_ascii_case(&b.name)
}

pub(crate) fn call(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let shared = weak.upgrade().ok_or("hoshi is closing")?;
    if tool != "watch_pull_request" {
        let url =
            (tool == "link_pull_request").then(|| arguments["url"].as_str().unwrap_or_default());
        let pr = change_link(&shared, caller, url).map_err(|e| e.to_string())?;
        return Ok(match pr {
            Some(pr) if url.is_some() => {
                json!({"number":pr.number,"url":pr.url,"head":pr.head_branch})
            }
            old => json!({"unlinked":old.map(|pr|pr.number)}),
        });
    }
    read_branches(weak, &[caller.to_owned()]);
    refresh_thread_origin(&shared, caller);
    let (job, mut revision) = {
        let mut state = lock(&shared);
        let branch = state
            .link_thread(caller)
            .map_err(|e| e.to_string())?
            .branch
            .clone();
        let linked = state.pull_request_links.get(caller).copied();
        let (forge, repository) =
            state
                .pull_request_target_of(caller)
                .ok_or(if linked.is_some() {
                    "linked repository unavailable, unlink the pull request first"
                } else {
                    "this project has no connected forge"
                })?;
        if state.pull_requests.get(caller).is_some_and(|pr| {
            !pr.state.is_finished()
                && linked.map_or(Some(&pr.head_branch) == branch.as_ref(), |n| n == pr.number)
        }) {
            return state.watch_pull_request(caller);
        }
        let source = match linked {
            Some(n) => PullRequestSource::Linked(n),
            None => {
                PullRequestSource::Branch(branch.ok_or("the thread has no checked out branch")?)
            }
        };
        (
            PullRequestJob {
                thread_id: caller.into(),
                source,
                repository,
                forge,
            },
            state.pull_requests.revision(caller),
        )
    };
    for attempt in 0..2 {
        let result = job.read().map_err(|e| e.to_string())?;
        let mut state = lock(&shared);
        if !state.current_pull_request_job(&job)
            || state
                .pull_request_target_of(caller)
                .is_none_or(|(_, repo)| !same_repository(&repo, &job.repository))
        {
            return Err("the thread's branch or linked pull request changed during lookup".into());
        }
        if state.pull_requests.revision(caller) == revision {
            state.apply_pull_request_sync(&job, revision, Ok(result));
            return state.watch_pull_request(caller);
        }
        if state.pull_requests.get(caller).is_some_and(|pr| {
            !pr.state.is_finished()
                && match &job.source {
                    PullRequestSource::Linked(n) => pr.number == *n,
                    PullRequestSource::Branch(branch) => pr.head_branch == *branch,
                }
        }) {
            return state.watch_pull_request(caller);
        }
        if attempt == 0 {
            revision = state.pull_requests.revision(caller);
        }
    }
    Err("the pull request changed during lookup, retry watching it".into())
}

impl Engine {
    pub fn linked_thread_ids(&self) -> std::collections::HashSet<String> {
        lock(&self.state)
            .pull_request_links
            .keys()
            .cloned()
            .collect()
    }

    pub fn has_pull_request_link(&self, thread_id: &str) -> bool {
        lock(&self.state).pull_request_links.contains_key(thread_id)
    }

    pub fn set_pull_request_link(
        &self,
        thread_id: &str,
        url: Option<&str>,
    ) -> Result<(), CommandError> {
        change_link(&self.state, thread_id, url).map(|_| ())
    }
}

fn change_link(
    shared: &Mutex<State>,
    caller: &str,
    url: Option<&str>,
) -> Result<Option<PullRequest>, CommandError> {
    if url.is_some() {
        refresh_thread_origin(shared, caller);
    }
    let (forge, repository, number, request) = {
        let mut state = lock(shared);
        state.check_link_change(caller)?;
        let Some(url) = url else {
            state.link_requests.remove(caller);
            if !state.pull_request_links.contains_key(caller) {
                return Ok(None);
            }
            let old = state.pull_requests.get(caller).cloned();
            state.set_link(caller, None)?;
            return Ok(old);
        };
        let (target, number) =
            parse_pull_request_url(url.trim()).ok_or(CommandError::InvalidPullRequestLink)?;
        let (forge, repository) = state
            .project_forge(caller)
            .ok_or(CommandError::ForgeUnavailable)?;
        if !same_repository(&target, &repository) {
            return Err(CommandError::InvalidPullRequestLink);
        }
        let request = Arc::new(());
        state.link_requests.insert(caller.into(), request.clone());
        (forge, repository, number, request)
    };
    let result = forge.pull_request(&repository, number);
    let mut state = lock(shared);
    if state
        .link_requests
        .get(caller)
        .is_none_or(|latest| !Arc::ptr_eq(latest, &request))
    {
        return Err(CommandError::ThreadBusy {
            thread_id: caller.into(),
        });
    }
    state.link_requests.remove(caller);
    let pr = result.map_err(forge_error)?;
    if state
        .project_forge(caller)
        .is_none_or(|(_, current)| !same_repository(&current, &repository))
    {
        return Err(CommandError::ThreadBusy {
            thread_id: caller.into(),
        });
    }
    if pr.number != number
        || parse_pull_request_url(&pr.url)
            .is_none_or(|(repo, n)| n != number || !same_repository(&repo, &repository))
    {
        return Err(CommandError::InvalidPullRequestLink);
    }
    state.set_link(caller, Some(pr.clone()))?;
    Ok(Some(pr))
}

impl State {
    fn link_thread(&self, caller: &str) -> Result<&hoshi_core::Thread, CommandError> {
        let thread = self
            .model
            .thread(caller)
            .ok_or_else(|| CommandError::ThreadNotFound {
                thread_id: caller.into(),
            })?;
        if thread.parent_thread_id.is_some() || thread.project_id.is_none() {
            return Err(CommandError::ForgeUnavailable);
        }
        Ok(thread)
    }

    fn check_link_change(&self, caller: &str) -> Result<&hoshi_core::Thread, CommandError> {
        if self.thread_ops.contains_key(caller) {
            return Err(CommandError::ThreadBusy {
                thread_id: caller.into(),
            });
        }
        self.link_thread(caller)
    }

    fn set_link(&mut self, caller: &str, pr: Option<PullRequest>) -> Result<(), CommandError> {
        let watching = self.check_link_change(caller)?.watching_pull_request;
        let changed =
            pr.as_ref().map(|pr| &pr.url) != self.pull_requests.get(caller).map(|pr| &pr.url);
        let mut ended = Vec::new();
        if watching && (pr.is_none() || changed) {
            if !self.link_is_elsewhere(caller) {
                return Err(CommandError::PullRequestWatched);
            }
            ended = record_pull_request_watch(&self.model, caller, false);
        }
        let update = ThreadPullRequest {
            thread_id: caller.to_owned(),
            pull_request: pr,
        };
        if changed || update.pull_request.is_none() {
            let link = PullRequestWrite::Link {
                thread_id: caller,
                pr: update.pull_request.as_ref(),
            };
            self.commit_with(&ended, &now(), Some(link))?;
            self.watches.remove(caller);
            self.watch_reads.remove(caller);
            self.pending_wakes.remove(caller);
        } else if let Some(pr) = &update.pull_request {
            self.store.link_pull_request(caller, pr).map_err(internal)?;
        }
        if let Some(pr) = &update.pull_request {
            self.pull_request_links.insert(caller.to_owned(), pr.number);
            self.pull_requests.record(
                caller,
                pr.forge,
                Ok(Some(pr.clone())),
                watching,
                Instant::now(),
                Utc::now(),
            );
        } else {
            self.pull_request_links.remove(caller);
            self.pull_requests.forget(caller);
            self.wake_sync();
        }
        self.pull_request_cache.forget(caller);
        (self.notify)(Notification::PullRequest(update));
        Ok(())
    }
}
