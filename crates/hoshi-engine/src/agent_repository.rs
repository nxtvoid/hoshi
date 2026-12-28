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
    /// See [`repository_key`]. `None` once the conversation went back to, or was forked from,
    /// a point `origin` may have moved after.
    pub(crate) repository: Option<String>,
    /// The pull requests it read there, once `origin` moved to it from another one it knew;
    /// `None` while it knew no other.
    read: Option<BTreeSet<u32>>,
}

impl KnownRepository {
    fn first(repository: &RepositoryRef) -> Self {
        Self {
            repository: Some(repository_key(repository)),
            read: None,
        }
    }

    /// What is known of a conversation cut at an earlier point of this one: which reads it
    /// still has isn't.
    fn earlier(&self) -> Self {
        match self.read {
            None => self.clone(),
            Some(_) => Self {
                repository: None,
                read: Some(BTreeSet::new()),
            },
        }
    }
}

pub(crate) fn full_name(repository: &RepositoryRef) -> String {
    format!(
        "{}/{}/{}",
        repository.host, repository.owner, repository.name
    )
}

/// A point of a thread's conversation: its rewinds so far and the turn it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Moment(u32, Option<String>);

impl State {
    /// Where the thread's conversation is, for what its agent asks for now.
    pub(crate) fn agent_moment(&self, thread_id: &str) -> Moment {
        Moment(
            self.agent_rewinds.get(thread_id).copied().unwrap_or(0),
            self.model
                .thread(thread_id)
                .and_then(|thread| thread.active_turn_id.clone()),
        )
    }

    /// The agent read pull request `number` in `repository`, or read that its branch has none.
    /// Not when the conversation left the moment it `asked`: it never got the answer.
    pub(crate) fn agent_read(
        &mut self,
        thread_id: &str,
        asked: &Moment,
        repository: &RepositoryRef,
        number: Option<u32>,
    ) {
        if self.agent_moment(thread_id) != *asked {
            return;
        }
        let key = repository_key(repository);
        let before = self.agent_repositories.get(thread_id);
        let mut known = match before {
            None => KnownRepository::first(repository),
            Some(known) if known.repository.as_ref() == Some(&key) => known.clone(),
            Some(_) => KnownRepository {
                repository: Some(key),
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

    /// The thread's agent starts a turn, so from here on it knows the project's repository.
    pub(crate) fn agent_starts(&mut self, thread_id: &str) {
        let repository = self
            .model
            .thread(thread_id)
            .and_then(|thread| self.repositories.get(thread.project_id.as_ref()?))
            .cloned();
        if let Some(repository) = repository {
            self.remember_agent_repository(thread_id, &repository);
        }
    }

    /// The thread's conversation went back to an earlier point.
    pub(crate) fn agent_rewound(&mut self, thread_id: &str) {
        *self.agent_rewinds.entry(thread_id.to_owned()).or_default() += 1;
        if let Some(known) = self.agent_repositories.get_mut(thread_id) {
            *known = known.earlier();
        }
    }

    /// `thread_id` starts from an earlier point of the conversation of `source`.
    pub(crate) fn agent_forked(&mut self, source: &str, thread_id: &str) {
        if let Some(known) = self.agent_repositories.get(source) {
            self.agent_repositories
                .insert(thread_id.to_owned(), known.earlier());
            self.save_recovery(thread_id);
        }
    }

    /// The agent of `caller` gives `thread_id` its work, and with it the numbers it knows.
    pub(crate) fn agent_instructs(&mut self, caller: &str, thread_id: &str) {
        if let Some(known) = self.agent_repositories.get(caller).cloned() {
            self.agent_repositories.insert(thread_id.to_owned(), known);
            self.save_recovery(thread_id);
        }
    }

    /// The agent of `to` gets words of `from`'s conversation, and with them numbers that may be
    /// of another repository than the one it knows.
    pub(crate) fn agent_told(&mut self, from: &str, to: &str) {
        let project = |id: &str| self.model.thread(id)?.project_id.clone();
        if from == to || project(from).is_none() || project(from) != project(to) {
            return;
        }
        self.agent_starts(to);
        let (Some(from), Some(known)) = (
            self.agent_repositories.get(from),
            self.agent_repositories.get(to),
        ) else {
            return;
        };
        let same = from.repository == known.repository;
        if known.read.is_some() || (same && from.read.is_none()) {
            return;
        }
        let known = KnownRepository {
            repository: known.repository.clone(),
            read: from.read.clone().filter(|_| same).or(Some(BTreeSet::new())),
        };
        self.agent_repositories.insert(to.to_owned(), known);
        self.save_recovery(to);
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
        if known.repository.as_ref() != Some(&repository_key(repository)) {
            let from = known
                .repository
                .as_deref()
                .and_then(|known| known.split_once(':'))
                .map(|(_, old)| format!(" from {old}"))
                .unwrap_or_default();
            return Err(format!(
                "nothing was done: the project's `origin` moved{from} to {name}, so numbers and ids you had may name something else. Call pull_request_read, check that is where you mean to act, then call again"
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
