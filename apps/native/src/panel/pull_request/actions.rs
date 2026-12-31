use crate::m;
use hoshi_core::{
    CommandError, ForgeKind, MergeBlocker as ForgeMergeBlocker, MergeMethod, Mergeability,
    PullRequest, PullRequestAction, PullRequestDetail, PullRequestLabel, PullRequestState,
    ReviewState, ReviewerCandidate,
};
use hoshi_engine::Engine;

/// The forge calls the pull request surface makes; the engine in the app, a fake in tests.
pub trait PullRequestForge: Send + Sync + 'static {
    fn act(
        &self,
        thread_id: &str,
        url: &str,
        forge_id: &str,
        action: &PullRequestAction,
    ) -> Result<(), CommandError>;

    fn reviewer_candidates(
        &self,
        thread_id: &str,
        query: &str,
    ) -> Result<Vec<ReviewerCandidate>, CommandError>;

    fn labels(&self, thread_id: &str) -> Result<Vec<PullRequestLabel>, CommandError>;
}

impl PullRequestForge for Engine {
    fn act(
        &self,
        thread_id: &str,
        url: &str,
        forge_id: &str,
        action: &PullRequestAction,
    ) -> Result<(), CommandError> {
        self.run_pull_request_action(thread_id, url, forge_id, action)
    }

    fn reviewer_candidates(
        &self,
        thread_id: &str,
        query: &str,
    ) -> Result<Vec<ReviewerCandidate>, CommandError> {
        Engine::reviewer_candidates(self, thread_id, query)
    }

    fn labels(&self, thread_id: &str) -> Result<Vec<PullRequestLabel>, CommandError> {
        self.repository_labels(thread_id)
    }
}

/// What a failed forge call reads as: the forge's own words when it refused.
pub fn forge_error_message(error: &CommandError) -> String {
    match error {
        CommandError::ForgeUnauthorized => m::forge_error_unauthorized(),
        CommandError::ForgeRateLimited => m::forge_error_rate_limited(),
        CommandError::ForgeRejected { detail } => detail.clone(),
        CommandError::ReviewersNamedAlike { name } => m::reviewers_named_alike(name),
        CommandError::UnknownReviewers => m::reviewers_unknown(),
        CommandError::AuthorAsReviewer => m::author_as_reviewer(),
        CommandError::ForgeUnreachable { .. } => m::forge_error_unreachable(),
        _ => m::forge_error_unavailable(),
    }
}

pub fn checkout_command(pull_request: &PullRequest) -> String {
    match pull_request.forge {
        ForgeKind::Github => format!("gh pr checkout {}", pull_request.number),
        ForgeKind::Bitbucket => format!(
            "git fetch origin {0} && git switch {0}",
            pull_request.head_branch
        ),
    }
}

pub fn merge_method_label(method: MergeMethod) -> String {
    match method {
        MergeMethod::Merge => m::merge_method_merge(),
        MergeMethod::Squash => m::merge_method_squash(),
        MergeMethod::Rebase => m::merge_method_rebase(),
        MergeMethod::FastForward => m::merge_method_fast_forward(),
    }
}

/// Why the pull request can't be merged now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeBlocker {
    Permission,
    Draft,
    Conflicts,
    /// A rule the forge holds the merge back for.
    Rule(ForgeMergeBlocker),
}

impl MergeBlocker {
    pub fn label(&self, base_branch: &str) -> String {
        let counted =
            |current: Option<u32>,
             required: Option<u32>,
             plain: fn() -> String,
             count: fn(u32, u32) -> String| match (current, required) {
                (Some(current), Some(required)) => count(current, required),
                _ => plain(),
            };
        match self {
            Self::Permission | Self::Rule(ForgeMergeBlocker::Permission) => {
                m::merge_blocked_permission()
            }
            Self::Draft => m::merge_blocked_draft(),
            Self::Conflicts | Self::Rule(ForgeMergeBlocker::Conflicts) => {
                m::merge_blocked_conflicts()
            }
            Self::Rule(ForgeMergeBlocker::Queued) => m::merge_blocked_queued(),
            Self::Rule(ForgeMergeBlocker::Approvals {
                required,
                current,
                default_reviewers: false,
            }) => counted(
                *current,
                *required,
                m::merge_blocked_approvals,
                m::merge_blocked_approvals_count,
            ),
            Self::Rule(ForgeMergeBlocker::Approvals {
                required,
                current,
                default_reviewers: true,
            }) => counted(
                *current,
                *required,
                m::merge_blocked_default_reviewers,
                m::merge_blocked_default_reviewers_count,
            ),
            Self::Rule(ForgeMergeBlocker::Builds { required, current }) => counted(
                *current,
                *required,
                m::merge_blocked_builds,
                m::merge_blocked_builds_count,
            ),
            Self::Rule(ForgeMergeBlocker::OpenTasks) => m::merge_blocked_tasks(),
            Self::Rule(ForgeMergeBlocker::ChangesRequested) => m::merge_blocked_changes_requested(),
            Self::Rule(ForgeMergeBlocker::Behind { .. }) => m::merge_blocked_behind(base_branch),
            Self::Rule(ForgeMergeBlocker::Other { name: Some(name) }) => {
                m::merge_blocked_check(name)
            }
            Self::Rule(ForgeMergeBlocker::Other { name: None }) => m::merge_blocked_rule(),
        }
    }
}

pub fn merge_blocker(
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
) -> Option<MergeBlocker> {
    let forge_says = |blocker: ForgeMergeBlocker| detail.merge_blockers.contains(&blocker);
    if !detail.can_edit || forge_says(ForgeMergeBlocker::Permission) {
        Some(MergeBlocker::Permission)
    } else if pull_request.state == PullRequestState::Draft {
        Some(MergeBlocker::Draft)
    } else if detail.mergeability == Mergeability::Conflicting
        || forge_says(ForgeMergeBlocker::Conflicts)
    {
        Some(MergeBlocker::Conflicts)
    } else {
        detail
            .merge_blockers
            .first()
            .cloned()
            .map(MergeBlocker::Rule)
    }
}

/// The merge menu shows while the pull request can still be merged some way.
pub fn shows_merge(pull_request: &PullRequest, detail: &PullRequestDetail) -> bool {
    !matches!(
        pull_request.state,
        PullRequestState::Merged | PullRequestState::Closed
    ) && !detail.merge_methods.is_empty()
}

/// "ana, bo requested changes", when someone did.
pub fn changes_requested_warning(detail: &PullRequestDetail) -> Option<String> {
    let names: Vec<&str> = detail
        .votes()
        .filter(|reviewer| reviewer.state == ReviewState::ChangesRequested)
        .map(|reviewer| reviewer.name.as_str())
        .collect();
    (!names.is_empty()).then(|| m::merge_changes_requested(names.join(", ")))
}

/// The merge confirmation's text, after the warning when there is one.
pub fn merge_question(
    pull_request: &PullRequest,
    method: MergeMethod,
    warning: Option<&str>,
) -> String {
    let question = m::merge_confirm(
        &pull_request.base_branch,
        merge_method_label(method),
        pull_request.number,
    );
    match warning {
        Some(warning) => format!("{warning}. {question}"),
        None => question,
    }
}

/// What the "…" menu offers beyond opening and copying.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateActions {
    /// Ready for review or back to draft.
    pub toggle_draft: bool,
    /// Close when open, reopen when closed.
    pub close_or_reopen: bool,
    pub open: bool,
}

pub fn state_actions(
    pull_request: &PullRequest,
    detail: Option<&PullRequestDetail>,
) -> StateActions {
    let open = matches!(
        pull_request.state,
        PullRequestState::Open | PullRequestState::Draft
    );
    let can_edit = detail.is_some_and(|detail| detail.can_edit)
        && pull_request.state != PullRequestState::Merged;
    if !can_edit {
        return StateActions {
            open,
            ..StateActions::default()
        };
    }
    StateActions {
        toggle_draft: open && detail.is_some_and(|detail| detail.supports.draft),
        close_or_reopen: open || detail.is_some_and(|detail| detail.supports.reopen),
        open,
    }
}

/// How the signed-in account voted on a pull request someone else opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Votes {
    pub approved: bool,
    pub changes_requested: bool,
}

/// `None` when the account can't vote: the forge doesn't let hoshi, or the pull request is
/// finished. Bitbucket lets the author vote on their own.
pub fn votes(
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
    viewer: Option<&str>,
) -> Option<Votes> {
    let viewer = viewer?;
    if !detail.supports.votes || !can_comment(pull_request) {
        return None;
    }
    let state = detail
        .votes()
        .find(|reviewer| reviewer.name.eq_ignore_ascii_case(viewer))
        .map(|reviewer| reviewer.state);
    Some(Votes {
        approved: state == Some(ReviewState::Approved),
        changes_requested: state == Some(ReviewState::ChangesRequested),
    })
}

/// Reviewers, labels and the description can change.
pub fn editable(pull_request: &PullRequest, detail: &PullRequestDetail) -> bool {
    detail.can_edit && pull_request.state != PullRequestState::Merged
}

/// Comments can be added while the pull request is open.
pub fn can_comment(pull_request: &PullRequest) -> bool {
    matches!(
        pull_request.state,
        PullRequestState::Open | PullRequestState::Draft
    )
}

/// The candidates a review can be asked of: not the author, not who is asked already. Those
/// who share a login all stay, as it doesn't say which of them is meant.
pub fn reviewer_choices(
    candidates: &[ReviewerCandidate],
    author: Option<&str>,
    current: &[&str],
) -> Vec<ReviewerCandidate> {
    candidates
        .iter()
        .filter(|each| {
            let login = each.login.as_str();
            let taken = Some(login) == author || current.contains(&login);
            !taken || each.shares_login
        })
        .cloned()
        .collect()
}

/// The labels whose name holds `query`, ignoring case.
pub fn matching_labels<'a>(
    labels: &'a [PullRequestLabel],
    query: &str,
) -> Vec<&'a PullRequestLabel> {
    let needle = query.trim().to_lowercase();
    labels
        .iter()
        .filter(|label| label.name.to_lowercase().contains(&needle))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        ForgeMergeBlocker, MergeBlocker, StateActions, Votes, can_comment,
        changes_requested_warning, checkout_command, editable, forge_error_message,
        matching_labels, merge_blocker, merge_question, reviewer_choices, shows_merge,
        state_actions, votes,
    };
    use hoshi_core::{
        ChecksState, CommandError, ForgeKind, MergeMethod, Mergeability, PullRequest,
        PullRequestDetail, PullRequestLabel, PullRequestState, PullRequestSupport, ReviewState,
        Reviewer, ReviewerCandidate,
    };

    fn pull_request(state: PullRequestState) -> PullRequest {
        PullRequest {
            forge: ForgeKind::Github,
            number: 7,
            title: "t".into(),
            url: "u".into(),
            author: Some("me".into()),
            head_branch: "feature/x".into(),
            head_sha: None,
            base_branch: "main".into(),
            state,
            checks: Some(ChecksState::Passing),
            unresolved_comments: 0,
            open_tasks: 0,
            changes_requested: false,
            turn: None,
            conflicts: false,
            additions: 0,
            deletions: 0,
            updated_at: "2026-11-12T10:00:00Z".into(),
        }
    }

    fn detail() -> PullRequestDetail {
        PullRequestDetail {
            supports: PullRequestSupport::github(),
            forge_id: "id".into(),
            repository: "a/b".into(),
            mergeability: Mergeability::Mergeable,
            merge_methods: vec![MergeMethod::Squash],
            can_edit: true,
            body: String::new(),
            changed_files: 0,
            reviewers: Vec::new(),
            voters: Vec::new(),
            labels: Vec::new(),
            checks: Vec::new(),
            review_threads: Vec::new(),
            tasks: Vec::new(),
            pending_comments: Vec::new(),
            merge_blockers: Vec::new(),
            timeline: Vec::new(),
        }
    }

    #[test]
    fn merging_is_blocked_by_permission_then_draft_then_conflicts() {
        let open = pull_request(PullRequestState::Open);
        assert_eq!(merge_blocker(&open, &detail()), None);
        let conflicting = PullRequestDetail {
            mergeability: Mergeability::Conflicting,
            ..detail()
        };
        assert_eq!(
            merge_blocker(&open, &conflicting),
            Some(MergeBlocker::Conflicts)
        );
        let draft = pull_request(PullRequestState::Draft);
        assert_eq!(
            merge_blocker(&draft, &conflicting),
            Some(MergeBlocker::Draft)
        );
        let read_only = PullRequestDetail {
            can_edit: false,
            ..conflicting
        };
        assert_eq!(
            merge_blocker(&draft, &read_only),
            Some(MergeBlocker::Permission)
        );
    }

    #[test]
    fn the_forge_s_rules_block_after_permission_draft_and_conflicts() {
        let open = pull_request(PullRequestState::Open);
        let approvals = ForgeMergeBlocker::Approvals {
            required: Some(2),
            current: Some(1),
            default_reviewers: false,
        };
        let mut ruled = PullRequestDetail {
            pending_comments: Vec::new(),
            merge_blockers: vec![approvals.clone(), ForgeMergeBlocker::Conflicts],
            ..detail()
        };
        assert_eq!(merge_blocker(&open, &ruled), Some(MergeBlocker::Conflicts));
        ruled.merge_blockers.pop();
        let blocker = merge_blocker(&open, &ruled).unwrap();
        assert_eq!(blocker, MergeBlocker::Rule(approvals));
        assert_eq!(blocker.label("main"), "Needs more approvals (1 of 2)");
        assert_eq!(
            MergeBlocker::Rule(ForgeMergeBlocker::Behind {
                maximum: None,
                current: None
            })
            .label("main"),
            "Update the branch first: it's too far behind main"
        );
        assert_eq!(
            merge_blocker(&pull_request(PullRequestState::Draft), &ruled),
            Some(MergeBlocker::Draft)
        );
    }

    #[test]
    fn the_merge_menu_hides_once_finished_or_without_methods() {
        assert!(shows_merge(
            &pull_request(PullRequestState::Open),
            &detail()
        ));
        assert!(shows_merge(
            &pull_request(PullRequestState::Draft),
            &detail()
        ));
        assert!(!shows_merge(
            &pull_request(PullRequestState::Merged),
            &detail()
        ));
        assert!(!shows_merge(
            &pull_request(PullRequestState::Closed),
            &detail()
        ));
        let none = PullRequestDetail {
            merge_methods: Vec::new(),
            ..detail()
        };
        assert!(!shows_merge(&pull_request(PullRequestState::Open), &none));
    }

    #[test]
    fn requested_changes_warn_before_the_question() {
        let mut detail = detail();
        let open = pull_request(PullRequestState::Open);
        assert_eq!(changes_requested_warning(&detail), None);
        assert_eq!(
            merge_question(&open, MergeMethod::Squash, None),
            "Merge #7 into main (Squash and merge)?"
        );
        detail.reviewers = ["ana", "bo", "cy"]
            .into_iter()
            .zip([
                ReviewState::ChangesRequested,
                ReviewState::Approved,
                ReviewState::ChangesRequested,
            ])
            .map(|(name, state)| Reviewer {
                name: name.into(),
                state,
            })
            .collect();
        let warning = changes_requested_warning(&detail).unwrap();
        assert_eq!(warning, "ana, cy requested changes");
        assert_eq!(
            merge_question(&open, MergeMethod::Rebase, Some(&warning)),
            "ana, cy requested changes. Merge #7 into main (Rebase and merge)?"
        );
    }

    #[test]
    fn the_menu_offers_state_changes_only_to_editors() {
        let open = pull_request(PullRequestState::Open);
        assert_eq!(
            state_actions(&open, Some(&detail())),
            StateActions {
                toggle_draft: true,
                close_or_reopen: true,
                open: true,
            }
        );
        assert_eq!(
            state_actions(&open, None),
            StateActions {
                open: true,
                ..StateActions::default()
            }
        );
        let closed = pull_request(PullRequestState::Closed);
        let bitbucket = PullRequestDetail {
            supports: PullRequestSupport {
                labels: false,
                draft: true,
                reopen: false,
                tasks: true,
                edit_comments: true,
                votes: true,
                comments_beside_review: true,
            },
            ..detail()
        };
        assert_eq!(
            state_actions(&closed, Some(&bitbucket)),
            StateActions::default()
        );
        for state in [PullRequestState::Open, PullRequestState::Draft] {
            assert!(state_actions(&pull_request(state), Some(&bitbucket)).toggle_draft);
        }
        assert!(state_actions(&closed, Some(&detail())).close_or_reopen);
        let merged = pull_request(PullRequestState::Merged);
        assert_eq!(
            state_actions(&merged, Some(&detail())),
            StateActions::default()
        );
        assert!(!editable(&merged, &detail()));
        assert!(editable(&open, &detail()));
        assert!(can_comment(&pull_request(PullRequestState::Draft)));
        assert!(!can_comment(&closed));
    }

    #[test]
    fn an_open_pull_request_takes_a_vote_where_the_forge_allows() {
        let open = pull_request(PullRequestState::Open);
        let mut bitbucket = PullRequestDetail {
            supports: PullRequestSupport {
                votes: true,
                ..PullRequestSupport::github()
            },
            ..detail()
        };
        assert_eq!(votes(&open, &detail(), Some("ana")), None);
        assert_eq!(votes(&open, &bitbucket, Some("Me")), Some(Votes::default()));
        assert_eq!(votes(&open, &bitbucket, None), None);
        assert_eq!(
            votes(
                &pull_request(PullRequestState::Merged),
                &bitbucket,
                Some("ana")
            ),
            None
        );
        assert_eq!(
            votes(&open, &bitbucket, Some("ana")),
            Some(Votes::default())
        );
        bitbucket.reviewers = vec![Reviewer {
            name: "Ana".into(),
            state: ReviewState::Approved,
        }];
        assert_eq!(
            votes(&open, &bitbucket, Some("ana")),
            Some(Votes {
                approved: true,
                changes_requested: false
            })
        );
    }

    #[test]
    fn checkout_follows_the_forge() {
        let mut open = pull_request(PullRequestState::Open);
        assert_eq!(checkout_command(&open), "gh pr checkout 7");
        open.forge = ForgeKind::Bitbucket;
        assert_eq!(
            checkout_command(&open),
            "git fetch origin feature/x && git switch feature/x"
        );
    }

    #[test]
    fn errors_read_as_the_web_shows_them() {
        assert_eq!(
            forge_error_message(&CommandError::ForgeRejected {
                detail: "Base branch was modified".into()
            }),
            "Base branch was modified"
        );
        assert_eq!(
            forge_error_message(&CommandError::ForgeUnreachable {
                detail: "dns".into()
            }),
            "Couldn't reach the forge. Check your connection."
        );
        assert_eq!(
            forge_error_message(&CommandError::ForgeUnavailable),
            "This pull request isn't available right now."
        );
    }

    #[test]
    fn reviewers_leave_out_the_author_and_who_is_asked() {
        let account = |id: &str, login: &str| ReviewerCandidate {
            id: id.into(),
            login: login.into(),
            name: None,
            shares_login: false,
        };
        let choices = |candidates: &[ReviewerCandidate]| {
            reviewer_choices(candidates, Some("me"), &["bo"])
                .into_iter()
                .map(|each| each.id)
                .collect::<Vec<_>>()
        };
        let mut candidates = vec![account("1", "me"), account("2", "ana"), account("3", "bo")];
        assert_eq!(choices(&candidates), ["2"]);
        candidates[2].shares_login = true;
        assert_eq!(choices(&candidates), ["2", "3"], "it may be the other bo");
        let labels = ["Bug", "ui", "debug"].map(|name| PullRequestLabel {
            name: name.into(),
            color: "fff000".into(),
        });
        let names = |query| {
            matching_labels(&labels, query)
                .into_iter()
                .map(|label| label.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(" BUG "), ["Bug", "debug"]);
        assert_eq!(names(""), ["Bug", "ui", "debug"]);
    }
}
