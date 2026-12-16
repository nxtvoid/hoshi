use crate::*;
use serde_json::{Value, json};

pub(crate) fn same_repository(a: &RepositoryRef, b: &RepositoryRef) -> bool {
    a == b
        || (a.forge == ForgeKind::Github
            && b.forge == ForgeKind::Github
            && a.host == b.host
            && a.owner.eq_ignore_ascii_case(&b.owner)
            && a.name.eq_ignore_ascii_case(&b.name))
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
    let (forge, repository, branch, revision) = {
        let mut state = lock(&shared);
        let branch = state
            .link_thread(caller)
            .map_err(|e| e.to_string())?
            .branch
            .clone();
        state.read_origin(caller);
        if state.pull_request_links.contains_key(caller)
            && state.pull_request_target_of(caller).is_none()
        {
            return Err("linked repository unavailable, unlink the pull request first".into());
        }
        if state.pull_request_links.contains_key(caller)
            || state.pull_requests.get(caller).is_some_and(|pr| {
                !pr.state.is_finished() && Some(&pr.head_branch) == branch.as_ref()
            })
        {
            return state.watch_pull_request(caller);
        }
        let (forge, repository) = state
            .pull_request_target_of(caller)
            .ok_or("this project has no connected forge")?;
        (
            forge,
            repository,
            branch,
            state.pull_requests.revision(caller),
        )
    };
    let branch = branch.ok_or("the thread has no checked out branch")?;
    let result = forge
        .pull_request_for_branch(&repository, &branch)
        .map_err(|e| e.to_string())?;
    let job = PullRequestJob {
        thread_id: caller.to_owned(),
        source: PullRequestSource::Branch(branch),
        repository,
        forge,
    };
    let mut state = lock(&shared);
    if !state.current_pull_request_job(&job) {
        return Err("the thread's branch or linked pull request changed during lookup".into());
    }
    state.apply_pull_request_sync(&job, revision, Ok(result));
    state.watch_pull_request(caller)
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
    let (forge, repository, number, previous) = {
        let mut state = lock(shared);
        state.link_thread(caller)?;
        let previous = state.pull_request_links.get(caller).copied();
        let Some(url) = url else {
            if previous.is_none() {
                return Ok(None);
            }
            let old = state.pull_requests.get(caller).cloned();
            state.set_link(caller, None)?;
            return Ok(old);
        };
        let (target, number) =
            parse_pull_request_url(url.trim()).ok_or(CommandError::InvalidPullRequestLink)?;
        state.read_origin(caller);
        let (forge, repository) = state
            .pull_request_target_of(caller)
            .ok_or(CommandError::ForgeUnavailable)?;
        if !same_repository(&target, &repository) {
            return Err(CommandError::InvalidPullRequestLink);
        }
        (forge, repository, number, previous)
    };
    let pr = forge
        .pull_request(&repository, number)
        .map_err(forge_error)?;
    let mut state = lock(shared);
    if state.pull_request_links.get(caller).copied() != previous
        || state
            .pull_request_target_of(caller)
            .is_none_or(|(_, current)| !same_repository(&current, &repository))
        || pr.number != number
        || parse_pull_request_url(&pr.url)
            .is_none_or(|(repo, n)| n != number || !same_repository(&repo, &repository))
    {
        return Err(CommandError::ThreadBusy {
            thread_id: caller.into(),
        });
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

    fn set_link(&mut self, caller: &str, pr: Option<PullRequest>) -> Result<(), CommandError> {
        let watching = self.link_thread(caller)?.watching_pull_request;
        let number = pr.as_ref().map(|pr| pr.number);
        if watching && (number.is_none() || number != self.pull_requests.number(caller)) {
            return Err(CommandError::PullRequestWatched);
        }
        let changed = number != self.pull_requests.number(caller);
        let update = ThreadPullRequest {
            thread_id: caller.to_owned(),
            pull_request: pr,
        };
        if let Some(pr) = &update.pull_request {
            self.store.link_pull_request(caller, pr).map_err(internal)?;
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
            self.store.unlink_pull_request(caller).map_err(internal)?;
            self.pull_request_links.remove(caller);
            self.pull_requests.forget(caller);
            self.wake_sync();
        }
        if changed || number.is_none() {
            self.pending_wakes.remove(caller);
        }
        self.pull_request_cache.forget(caller);
        (self.notify)(Notification::PullRequest(update));
        Ok(())
    }
}
