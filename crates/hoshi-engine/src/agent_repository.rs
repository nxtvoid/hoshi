//! Which pull requests each thread's agent may write to once `origin` moves: the numbers and
//! ids it had may name something else in the new repository.

use crate::State;
use crate::pull_request_watch::repository_key;
use hoshi_forge::RepositoryRef;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The repository a thread's agent knows its pull requests in. Kept across restarts, as its
/// session is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KnownRepository {
    /// See [`repository_key`].
    pub(crate) repository: String,
    /// The pull requests it read there, once `origin` moved to it from another one it knew;
    /// `None` while it knew no other.
    read: Option<BTreeSet<u32>>,
}

impl KnownRepository {
    fn first(repository: &RepositoryRef) -> Self {
        Self {
            repository: repository_key(repository),
            read: None,
        }
    }
}

pub(crate) fn full_name(repository: &RepositoryRef) -> String {
    format!(
        "{}/{}/{}",
        repository.host, repository.owner, repository.name
    )
}

impl State {
    /// The agent read pull request `number` in `repository`, or read that its branch has none.
    pub(crate) fn agent_read(
        &mut self,
        thread_id: &str,
        repository: &RepositoryRef,
        number: Option<u32>,
    ) {
        let key = repository_key(repository);
        let before = self.agent_repositories.get(thread_id);
        let mut known = match before {
            None => KnownRepository::first(repository),
            Some(known) if known.repository == key => known.clone(),
            Some(_) => KnownRepository {
                repository: key,
                read: Some(BTreeSet::new()),
            },
        };
        if let Some(read) = &mut known.read {
            read.extend(number);
        }
        if before == Some(&known) {
            return;
        }
        self.agent_repositories.insert(thread_id.to_owned(), known);
        self.save_recovery(thread_id);
    }

    /// Notes that the thread's agent knew `repository` before `origin` moved.
    pub(crate) fn remember_agent_repository(
        &mut self,
        thread_id: &str,
        repository: &RepositoryRef,
    ) {
        if self.agent_repositories.contains_key(thread_id) {
            return;
        }
        self.agent_repositories
            .insert(thread_id.to_owned(), KnownRepository::first(repository));
        self.save_recovery(thread_id);
    }

    /// Refuses a write to a repository `origin` moved to and the agent hasn't read in, or to
    /// pull request `number` when it hasn't read that one there.
    pub(crate) fn refuse_unread(
        &self,
        thread_id: &str,
        repository: &RepositoryRef,
        number: Option<u32>,
    ) -> Result<(), String> {
        let Some(known) = self.agent_repositories.get(thread_id) else {
            return Ok(());
        };
        let name = full_name(repository);
        if known.repository != repository_key(repository) {
            let old = known
                .repository
                .split_once(':')
                .map_or(known.repository.as_str(), |(_, old)| old);
            return Err(format!(
                "nothing was done: the project's `origin` moved from {old} to {name}, so numbers and ids you had may name something else. Call pull_request_read, check that is where you mean to act, then call again"
            ));
        }
        match (number, &known.read) {
            (Some(number), Some(read)) if !read.contains(&number) => Err(format!(
                "nothing was done: the project's `origin` moved to {name}, and you haven't read #{number} there. Call pull_request_read with it, check it is the one you mean, then call again"
            )),
            _ => Ok(()),
        }
    }
}
