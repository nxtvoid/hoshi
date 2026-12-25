//! Removes the worktree folders of threads whose pull request merged, while the settings ask
//! for it: soon after it is turned on, and every hour. Only the folder goes; the branch stays
//! and the next message makes the folder again. Whatever a release refuses is kept: local
//! files, a working agent, an open terminal, a shared or adopted worktree. So is a branch that
//! moved past the commit the pull request merged. The last sweep's report stays for the settings.

use crate::terminal::Terminals;
use crate::{Notification, State, git, lock, release_worktree};
use hoshi_core::{CommandError, PullRequestState};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
const CHECK_EVERY: Duration = Duration::from_secs(30);
/// Shorter than any hash a forge or git shortens to, so an empty or odd one matches nothing.
const MIN_SHORT_HASH: usize = 7;

#[derive(Debug, Default)]
pub(crate) struct MergedWorktrees {
    on: bool,
    /// A sweep is due at the next check, as when the setting was just turned on.
    requested: bool,
    last: Option<MergedCleanup>,
}

/// Why a sweep kept a merged worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum KeptReason {
    /// Uncommitted or untracked files.
    Changes,
    /// Its agent is working.
    Working,
    /// A terminal is open in it.
    Terminal,
    /// Another thread works in it, or someone locked it.
    InUse,
    /// The branch has commits after the one the pull request merged.
    NewCommits,
    /// Git failed.
    Failed,
}

impl KeptReason {
    fn of(error: &CommandError) -> Self {
        match error {
            CommandError::PullRequestNotMerged { .. } => Self::NewCommits,
            CommandError::WorktreeDirty { .. } => Self::Changes,
            CommandError::ThreadBusy { .. } => Self::Working,
            CommandError::TerminalsOpen { .. } => Self::Terminal,
            CommandError::WorktreeShared { .. }
            | CommandError::WorktreeLocked { .. }
            | CommandError::WorktreeAdopted { .. } => Self::InUse,
            _ => Self::Failed,
        }
    }
}

/// What a sweep did, by thread id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedCleanup {
    pub at: SystemTime,
    pub removed: Vec<String>,
    pub kept: Vec<(String, KeptReason)>,
}

impl MergedWorktrees {
    pub(crate) fn set(&mut self, on: bool) {
        if on && !self.on {
            self.requested = true;
        }
        self.on = on;
    }

    /// Whether to sweep now, given when the last sweep ran.
    fn due(&mut self, last: Option<Instant>) -> bool {
        if !self.on {
            self.requested = false;
            return false;
        }
        let due = self.requested || last.is_none_or(|last| last.elapsed() >= SWEEP_EVERY);
        self.requested = false;
        due
    }

    pub(crate) fn last(&self) -> Option<MergedCleanup> {
        self.last.clone()
    }

    /// The last sweep, as a previous run left it.
    pub(crate) fn restore(&mut self, last: Option<MergedCleanup>) {
        self.last = last;
    }
}

/// Checks every little while whether a sweep is due, until the engine closes.
pub(crate) fn watch(state: Weak<Mutex<State>>, terminals: Weak<Terminals>) {
    thread::spawn(move || {
        let mut last = None;
        loop {
            thread::sleep(CHECK_EVERY);
            let (Some(shared), Some(terminals)) = (state.upgrade(), terminals.upgrade()) else {
                return;
            };
            if lock(&shared).merged_worktrees.due(last) {
                last = Some(Instant::now());
                sweep(&shared, &terminals);
            }
        }
    });
}

#[derive(PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) thread_id: String,
    root: String,
    path: String,
    branch: String,
    head: String,
}

impl Candidate {
    pub(crate) fn for_thread(state: &State, id: &str) -> Option<Self> {
        let thread = state.model.thread(id)?;
        if thread.archived
            || thread.worktree_released
            || thread.worktree_adopted
            || state.pull_request_links.contains_key(id)
        {
            return None;
        }
        let pr = state.pull_requests.get(id)?;
        if pr.state != PullRequestState::Merged || thread.branch.as_ref() != Some(&pr.head_branch) {
            return None;
        }
        Some(Self {
            thread_id: id.into(),
            root: state.project_root(thread).ok()?,
            path: thread.worktree_path.clone()?,
            branch: pr.head_branch.clone(),
            head: pr.head_sha.clone()?,
        })
    }

    pub(crate) fn matches_checkout(&self) -> bool {
        if matches!(std::path::Path::new(&self.path).try_exists(), Ok(false)) {
            return self.is_at_head(&self.root);
        }
        git::current_branch(&self.path).as_ref() == Some(&self.branch)
            && self.is_at_head(&self.path)
    }

    /// Bitbucket names a pull request's head by a short hash.
    fn is_at_head(&self, folder: &str) -> bool {
        self.head.len() >= MIN_SHORT_HASH
            && git::branch_tip(folder, &self.branch).is_some_and(|tip| tip.starts_with(&self.head))
    }
}

/// Removes every merged worktree folder that can go now, and keeps what it did.
pub(crate) fn sweep(shared: &Arc<Mutex<State>>, terminals: &Terminals) -> MergedCleanup {
    let candidates = {
        let state = lock(shared);
        state
            .model
            .threads()
            .filter_map(|thread| Candidate::for_thread(&state, &thread.id))
            .collect::<Vec<_>>()
    };
    let mut cleanup = MergedCleanup {
        at: SystemTime::now(),
        removed: Vec::new(),
        kept: Vec::new(),
    };
    for candidate in candidates {
        let thread_id = candidate.thread_id.clone();
        if !candidate.matches_checkout() {
            cleanup.kept.push((thread_id, KeptReason::NewCommits));
            continue;
        }
        match release_worktree(shared, terminals, &thread_id, Some(&candidate)) {
            Ok(()) => cleanup.removed.push(thread_id),
            Err(error) => {
                let reason = KeptReason::of(&error);
                if reason == KeptReason::Failed {
                    eprintln!("hoshi: kept the merged worktree of {thread_id}: {error}");
                }
                cleanup.kept.push((thread_id, reason));
            }
        }
    }
    let mut state = lock(shared);
    if let Err(error) = state.store.save_merged_cleanup(&cleanup) {
        eprintln!("hoshi: failed to keep the merged worktree cleanup: {error}");
    }
    state.merged_worktrees.last = Some(cleanup.clone());
    (state.notify)(Notification::MergedCleanup(cleanup.clone()));
    cleanup
}

#[cfg(test)]
mod tests {
    use super::MergedWorktrees;
    use std::time::{Duration, Instant};

    #[test]
    fn a_sweep_runs_once_turned_on_then_every_hour() {
        let mut sweeps = MergedWorktrees::default();
        assert!(!sweeps.due(None), "off by default");

        sweeps.set(true);
        let just_now = Some(Instant::now());
        assert!(sweeps.due(just_now), "turning it on sweeps at once");
        assert!(!sweeps.due(just_now));

        let long_ago = Instant::now().checked_sub(Duration::from_secs(2 * 60 * 60));
        assert!(sweeps.due(long_ago));

        sweeps.set(false);
        assert!(!sweeps.due(long_ago));
    }
}
