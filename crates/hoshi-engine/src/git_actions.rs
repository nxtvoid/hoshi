//! Commit, push and pull request actions on a thread's checkout, as t3code runs them.

use crate::source_control::{self, PushFailure};
use crate::{
    Engine, Notification, PullRequestJob, confirm_thread_origin, forge_error, git, lock,
    pull_request_link, read_branches, worktree,
};
use hoshi_core::{
    CommandError, GitAction, GitActionPhase, GitActionProgress, GitActionPullRequest,
    GitActionRequest, GitActionResult, GitStatus, PullRequestState,
};
use hoshi_forge::NewPullRequest;
use hoshi_providers::{CommitMessage, CommitMessageRequest, PullRequestTextRequest};
use std::sync::Arc;

impl Engine {
    /// What the thread's checkout allows: something to commit, push or pull.
    pub fn git_status(&self, thread_id: &str) -> Result<GitStatus, CommandError> {
        let cwd = self.repository_cwd(thread_id)?;
        source_control::status(&cwd).map_err(|detail| CommandError::GitFailed { detail })
    }

    /// Commits, pushes and opens a pull request as `request` asks, reporting each step as a
    /// [`Notification::GitActionProgress`]. Refused while the thread's agent works.
    pub fn run_git_action(
        &self,
        thread_id: &str,
        request: &GitActionRequest,
    ) -> Result<GitActionResult, CommandError> {
        let opens = matches!(
            request.action,
            GitAction::CommitPushPullRequest | GitAction::CreatePullRequest
        );
        if opens {
            confirm_thread_origin(&self.state, thread_id);
        }
        let (cwd, adapter, asked_repository, notify) = {
            let state = lock(&self.state);
            let thread =
                state
                    .model
                    .thread(thread_id)
                    .ok_or_else(|| CommandError::ThreadNotFound {
                        thread_id: thread_id.to_owned(),
                    })?;
            if opens && state.pull_request_links.contains_key(thread_id) {
                return Err(CommandError::PullRequestLinked);
            }
            if thread.active_turn_id.is_some() {
                return Err(CommandError::ThreadBusy {
                    thread_id: thread_id.to_owned(),
                });
            }
            (
                state.cwd(thread_id),
                state.adapter.clone(),
                state
                    .project_forge(thread_id)
                    .map(|(_, repository)| repository),
                state.notify.clone(),
            )
        };
        let cwd = self
            .repository_cwd(thread_id)
            .or_else(|error| cwd.ok_or(error))?;
        let progress = |phase| {
            notify(Notification::GitActionProgress(GitActionProgress {
                thread_id: thread_id.to_owned(),
                phase,
            }));
        };
        let failed = |detail: String| CommandError::GitFailed { detail };
        let owned = || thread_id.to_owned();
        let moved = || CommandError::OriginChanged { thread_id: owned() };
        let mut result = GitActionResult::default();
        let action = request.action;
        let pushes = matches!(
            action,
            GitAction::CommitPush
                | GitAction::CommitPushPullRequest
                | GitAction::Push
                | GitAction::CreatePullRequest
        );
        let asked_urls = if pushes {
            git::read_origin_push_urls(&cwd).map_err(failed)?
        } else {
            Vec::new()
        };

        if action == GitAction::Pull {
            progress(GitActionPhase::Pulling);
            source_control::pull(&cwd).map_err(failed)?;
            result.pulled = true;
        }

        let commits = matches!(
            action,
            GitAction::Commit | GitAction::CommitPush | GitAction::CommitPushPullRequest
        );
        if commits {
            let paths = request.paths.as_deref();
            let branch = git::current_branch(&cwd);
            let message = match request
                .message
                .as_deref()
                .and_then(source_control::split_message)
            {
                Some((subject, body)) => CommitMessage {
                    subject,
                    body,
                    branch: None,
                },
                None => {
                    let staged = source_control::preview(&cwd, paths).map_err(failed)?;
                    if staged.files.trim().is_empty() {
                        return Err(CommandError::NothingToCommit { thread_id: owned() });
                    }
                    progress(GitActionPhase::WritingCommitMessage);
                    let written = adapter.as_ref().and_then(|adapter| {
                        adapter.write_commit_message(&CommitMessageRequest {
                            branch: branch.clone().unwrap_or_default(),
                            files: staged.files,
                            patch: staged.patch,
                            recent_subjects: source_control::recent_subjects(&cwd),
                            wants_branch: request.new_branch,
                        })
                    });
                    written.ok_or_else(|| CommandError::CommitMessageUnavailable {
                        thread_id: owned(),
                    })?
                }
            };
            if request.new_branch {
                progress(GitActionPhase::CreatingBranch);
                let name = message
                    .branch
                    .as_deref()
                    .and_then(worktree::branch_name)
                    .or_else(|| worktree::branch_name(&message.subject))
                    .unwrap_or_else(|| "change".to_owned());
                let branch = free_branch(&cwd, &name);
                source_control::create_branch(&cwd, &branch).map_err(failed)?;
            }
            progress(GitActionPhase::Committing);
            let hash = source_control::commit(&cwd, paths, &message.subject, &message.body)
                .map_err(failed)?
                .ok_or_else(|| CommandError::NothingToCommit { thread_id: owned() })?;
            result.commit = Some(hash);
            result.subject = Some(message.subject);
        }

        if pushes {
            let branch = git::current_branch(&cwd)
                .ok_or_else(|| CommandError::DetachedHead { thread_id: owned() })?;
            let status = source_control::status(&cwd).map_err(failed)?;
            if !status.has_remote {
                return Err(CommandError::NoRemote { thread_id: owned() });
            }
            let expected_target = if opens {
                confirm_thread_origin(&self.state, thread_id);
                let (forge, repository) = {
                    let state = lock(&self.state);
                    if state.has_origin_failure_for_thread(thread_id) {
                        return Err(CommandError::ForgeUnavailable);
                    }
                    let target = state.project_forge(thread_id);
                    let repository = target.as_ref().map(|(_, repository)| repository);
                    if let (Some(asked), Some(now)) = (&asked_repository, repository)
                        && !pull_request_link::same_repository(asked, now)
                    {
                        return Err(moved());
                    }
                    target
                        .filter(|_| asked_repository.is_some())
                        .ok_or(CommandError::ForgeUnavailable)?
                };
                let push_target = source_control::verified_push_target(&cwd, &repository)
                    .ok_or(CommandError::ForgeUnavailable)?;
                Some((forge, repository, push_target))
            } else {
                None
            };
            let refused = |failure| match failure {
                PushFailure::Behind => CommandError::PushBehind { thread_id: owned() },
                PushFailure::WrongDestination => CommandError::ForgeUnavailable,
                PushFailure::Other(detail) => CommandError::GitFailed { detail },
            };
            let unpublished = !status.has_upstream || status.ahead > 0;
            if expected_target.is_none() && unpublished {
                if git::read_origin_push_urls(&cwd).map_err(failed)? != asked_urls {
                    return Err(moved());
                }
                progress(GitActionPhase::Pushing);
                if source_control::push(&cwd, &branch).map_err(refused)? {
                    result.pushed = Some(branch.clone());
                }
            }
            if let Some((forge, repository, push_target)) = expected_target {
                progress(GitActionPhase::Pushing);
                let pushed = source_control::push_to(&cwd, &push_target, &repository, &branch)
                    .map_err(refused)?;
                if pushed.updated {
                    result.pushed = Some(branch.clone());
                }
                let verify_target = || -> Result<(), CommandError> {
                    confirm_thread_origin(&self.state, thread_id);
                    let still_matches = {
                        let state = lock(&self.state);
                        !state.has_origin_failure_for_thread(thread_id)
                            && state.project_forge(thread_id).is_some_and(|(_, current)| {
                                pull_request_link::same_repository(&current, &repository)
                            })
                    };
                    let checkout_matches = source_control::verified_push_url(&cwd, &repository)
                        .is_some_and(|url| url == push_target.url);
                    if !still_matches || !checkout_matches {
                        return Err(CommandError::ForgeUnavailable);
                    }
                    Ok(())
                };
                verify_target()?;
                source_control::record_origin_tracking(&cwd, &branch, &pushed, unpublished);
                let existing = forge
                    .pull_request_for_branch(&repository, &branch)
                    .map_err(forge_error)?
                    .filter(|pull_request| {
                        matches!(
                            pull_request.state,
                            PullRequestState::Open | PullRequestState::Draft
                        )
                    });
                let (pull_request, existed) = match existing {
                    Some(pull_request) => (pull_request, true),
                    None => {
                        let (base, reference) = source_control::base_branch(&cwd, &branch)
                            .ok_or_else(|| CommandError::NoBaseBranch { thread_id: owned() })?;
                        progress(GitActionPhase::WritingPullRequest);
                        let range = source_control::range(&cwd, &reference).map_err(failed)?;
                        let fallback_title = range
                            .commits
                            .lines()
                            .last()
                            .and_then(|line| line.split_once(' '))
                            .map_or_else(|| branch.clone(), |(_, subject)| subject.to_owned());
                        let text = adapter.as_ref().and_then(|adapter| {
                            adapter.write_pull_request(&PullRequestTextRequest {
                                base: base.clone(),
                                head: branch.clone(),
                                commits: range.commits,
                                stat: range.stat,
                                patch: range.patch,
                                template: source_control::template(&cwd),
                                recent_subjects: source_control::recent_subjects(&cwd),
                            })
                        });
                        let (title, body) = text.map_or((fallback_title, String::new()), |text| {
                            (text.title, text.body)
                        });
                        progress(GitActionPhase::CreatingPullRequest);
                        verify_target()?;
                        let created = forge
                            .create_pull_request(
                                &repository,
                                &NewPullRequest {
                                    head: branch.clone(),
                                    base,
                                    title,
                                    body,
                                    draft: request.draft,
                                },
                            )
                            .map_err(forge_error)?;
                        (created, false)
                    }
                };
                result.pull_request = Some(GitActionPullRequest {
                    number: pull_request.number,
                    title: pull_request.title.clone(),
                    url: pull_request.url.clone(),
                    existing: existed,
                });
                let job = PullRequestJob {
                    thread_id: owned(),
                    source: crate::PullRequestSource::Branch(branch),
                    repository,
                    forge: Arc::clone(&forge),
                };
                lock(&self.state).record_pull_request(&job, Ok(Some(pull_request)));
            }
        }

        read_branches(&Arc::downgrade(&self.state), &[owned()]);
        {
            let mut state = lock(&self.state);
            state.pull_requests.check_soon(thread_id);
            state.wake_sync();
        }
        Ok(result)
    }
}

/// `hoshi/<name>`, or the first of `hoshi/<name>-2`… no branch has taken.
fn free_branch(dir: &str, name: &str) -> String {
    (1..=20)
        .map(|n| match n {
            1 => format!("hoshi/{name}"),
            _ => format!("hoshi/{name}-{n}"),
        })
        .find(|candidate| git::branch_tip(dir, candidate).is_none())
        .unwrap_or_else(|| format!("hoshi/{name}-{}", std::process::id()))
}
