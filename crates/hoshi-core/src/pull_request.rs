use serde::{Deserialize, Serialize};

/// A code host that serves pull requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForgeKind {
    Github,
    /// Bitbucket Cloud (bitbucket.org).
    Bitbucket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PullRequestState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PullRequestState {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Merged | Self::Closed)
    }
}

/// The combined result of a pull request's CI checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChecksState {
    Passing,
    Failing,
    Pending,
}

/// A pull request as every forge reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub forge: ForgeKind,
    pub number: u32,
    pub title: String,
    pub url: String,
    /// `None` when the author's account was deleted.
    pub author: Option<String>,
    pub head_branch: String,
    /// The commit its head branch was at when the forge was last asked. `None` in reads saved
    /// before hoshi kept it.
    #[serde(default)]
    pub head_sha: Option<String>,
    pub base_branch: String,
    pub state: PullRequestState,
    /// `None` when the pull request has no checks.
    pub checks: Option<ChecksState>,
    /// Open review threads whose last word isn't the author's.
    pub unresolved_comments: u32,
    /// Tasks still to do, which some repositories add to every pull request; only Bitbucket
    /// has them.
    #[serde(default)]
    pub open_tasks: u32,
    /// A reviewer asked for changes and hasn't approved since.
    #[serde(default)]
    pub changes_requested: bool,
    /// Whose move it waits on; `None` while nobody else has spoken, or it wasn't read.
    #[serde(default)]
    pub turn: Option<ReviewTurn>,
    /// It conflicts with its base branch; `false` while the forge hasn't worked that out.
    #[serde(default)]
    pub conflicts: bool,
    pub additions: u32,
    pub deletions: u32,
    /// RFC 3339.
    pub updated_at: String,
}

/// Whose move a pull request waits on, told by who spoke last. Commits never pass the
/// turn: a merge from the base branch or a partial fix answers nobody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReviewTurn {
    /// Someone asked something of the author after the author last answered.
    Author {
        by: String,
        ask: ReviewAsk,
        /// RFC 3339.
        at: String,
    },
    /// The author answered last.
    Reviewers {
        /// Who asked for changes, or else who spoke last before the answer.
        waiting_on: Vec<String>,
        /// RFC 3339.
        replied_at: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReviewAsk {
    Comment,
    ChangesRequested,
}

/// A comment, reply or request for changes by a person; approvals and bots are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewAction {
    pub by: String,
    pub ask: ReviewAsk,
    /// RFC 3339.
    pub at: String,
}

/// A reviewer's standing approval, which settles what they asked before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewApproval {
    pub by: String,
    /// RFC 3339.
    pub at: String,
}

impl ReviewTurn {
    /// `changes_requested_by` are the reviewers whose request for changes still stands.
    pub fn of(
        author: Option<&str>,
        actions: &[ReviewAction],
        changes_requested_by: &[String],
        approvals: &[ReviewApproval],
    ) -> Option<Self> {
        let author = author?;
        let dated: Vec<(i64, &ReviewAction)> = actions
            .iter()
            .filter_map(|action| Some((timestamp_millis(&action.at)?, action)))
            .filter(|(at, action)| {
                !approvals.iter().any(|approval| {
                    approval.by.eq_ignore_ascii_case(&action.by)
                        && timestamp_millis(&approval.at).is_some_and(|approved| approved >= *at)
                })
            })
            .collect();
        let latest = |mine: bool| {
            dated
                .iter()
                .filter(|(_, action)| action.by.eq_ignore_ascii_case(author) == mine)
                .max_by_key(|(at, _)| *at)
                .copied()
        };
        let (asked_at, ask) = latest(false)?;
        match latest(true) {
            Some((replied_at, reply)) if replied_at >= asked_at => Some(Self::Reviewers {
                waiting_on: if changes_requested_by.is_empty() {
                    vec![ask.by.clone()]
                } else {
                    changes_requested_by.to_vec()
                },
                replied_at: reply.at.clone(),
            }),
            replied => {
                let replied_at = replied.map(|(at, _)| at);
                let (_, ask) = dated
                    .iter()
                    .filter(|(at, action)| {
                        action.ask == ReviewAsk::ChangesRequested
                            && replied_at.is_none_or(|replied| *at > replied)
                    })
                    .max_by_key(|(at, _)| *at)
                    .copied()
                    .unwrap_or((asked_at, ask));
                Some(Self::Author {
                    by: ask.by.clone(),
                    ask: ask.ask,
                    at: ask.at.clone(),
                })
            }
        }
    }
}

/// Milliseconds since the Unix epoch for an RFC 3339 timestamp, whatever its offset.
pub fn timestamp_millis(text: &str) -> Option<i64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let rest = text.get(19..)?;
    let fraction_len = rest.strip_prefix('.').map_or(0, |digits| {
        digits.bytes().take_while(u8::is_ascii_digit).count()
    });
    let millis = match fraction_len {
        0 => 0,
        len => {
            let digits: String = rest[1..=len].chars().chain("000".chars()).take(3).collect();
            digits.parse::<i64>().ok()?
        }
    };
    let zone = &rest[if fraction_len > 0 {
        fraction_len + 1
    } else {
        0
    }..];
    let offset_minutes = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.get(..1)? {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let minutes = zone.get(4..6)?.parse::<i64>().ok()?;
            sign * (hours * 60 + minutes)
        }
    };
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1_000 + millis)
}

/// What an update on a watched pull request told the agent, for the UI to name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestUpdate {
    pub number: u32,
    /// Checks that failed since the last update.
    pub failed_checks: Vec<String>,
    pub checks_passed: bool,
    /// Every check was skipped, so none failed but none ran either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_skipped: bool,
    /// Comments and reviews since the last update.
    pub comments: u32,
    pub conflicting: bool,
    pub closed: bool,
    /// The watch ended with this update.
    pub stopped: bool,
}

/// What an agent watching its pull request was told so far. Kept across restarts, and
/// after the watch ends, so news from while hoshi was closed still wakes the agent and
/// watching again never repeats it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestWatch {
    pub number: u32,
    /// Forge repository key the watch belongs to, so a restart can tell whether `origin` moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The commit the checks below belong to; `None` until first read.
    pub head_sha: Option<String>,
    /// When `head_sha` was first read. RFC 3339; `None` in watches saved before hoshi kept it.
    #[serde(default)]
    pub head_seen_at: Option<String>,
    pub failed_checks: Vec<String>,
    pub passed: bool,
    /// `passed` was told of checks that were all skipped, so one that runs and passes is news.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_skipped: bool,
    pub conflicting: bool,
    /// Comments up to this moment were told. RFC 3339.
    pub remarks_through: String,
    /// The comments at `remarks_through` already told, since forges stamp them to the second.
    pub remark_ids: Vec<String>,
    /// Comment-only wakes in a row.
    pub wakes: u32,
}

/// One CI check of a pull request's latest commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheck {
    pub name: String,
    pub state: ChecksState,
    /// It ended without running, which forges report as passing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewComment {
    /// The forge's own id, to edit or delete it; empty in reads saved before hoshi kept it.
    #[serde(default)]
    pub id: String,
    pub author: Option<String>,
    pub body: String,
    /// RFC 3339.
    pub created_at: String,
    pub url: String,
    /// The markdown to edit: as the forge keeps it, with its mentions named. Empty when it
    /// is `body`.
    #[serde(default)]
    pub source: String,
    /// The people `body` mentions, as it names them: `Ana Lee` for `@Ana Lee`.
    #[serde(default)]
    pub mentions: Vec<String>,
}

/// A conversation on a line of the diff, or on the whole pull request where the forge lets
/// such a conversation be resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewThread {
    /// The forge's own id, to reply to or resolve the thread.
    pub id: String,
    /// `None` for a conversation on the whole pull request.
    #[serde(default)]
    pub path: Option<String>,
    /// `None` when the line is no longer in the diff.
    pub line: Option<u32>,
    /// The file `line` counts in.
    #[serde(default)]
    pub side: DiffSide,
    pub resolved: bool,
    pub comments: Vec<ReviewComment>,
}

/// Which file of a diff a line number counts in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiffSide {
    Old,
    #[default]
    New,
}

/// A line of a pull request's diff.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffPlace {
    pub path: String,
    pub line: u32,
    pub side: DiffSide,
}

/// A comment of the viewer's review only they see until they submit it. The forge keeps it,
/// so one written on its page is here too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingComment {
    /// Empty until read back from the forge.
    pub id: String,
    /// The thread it replies to, if any.
    pub thread_id: Option<String>,
    /// `None` for one on the whole pull request.
    pub path: Option<String>,
    pub line: Option<u32>,
    pub side: DiffSide,
    /// Markdown.
    pub body: String,
}

/// What a review says as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReviewVerdict {
    Comment,
    Approve,
    RequestChanges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReviewState {
    /// Asked to review, no review yet.
    Requested,
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reviewer {
    /// A user's login or a team's name.
    pub name: String,
    pub state: ReviewState,
}

/// An account that can be asked to review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerCandidate {
    /// What the forge tells it apart by, as two accounts can share a login on Bitbucket.
    pub id: String,
    pub login: String,
    pub name: Option<String>,
    /// Another account has the same login, found by the search or not.
    pub shares_login: bool,
}

/// Something to do before merging, kept apart from comments; only Bitbucket has them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestTask {
    pub id: String,
    pub body: String,
    pub resolved: bool,
    pub author: Option<String>,
    /// The comment it was added under, if any.
    pub comment_id: Option<String>,
    /// RFC 3339.
    pub created_at: String,
}

/// A rule the forge holds a merge back for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum MergeBlocker {
    /// The signed-in account may not merge into the base branch.
    Permission,
    Conflicts,
    /// It waits in the base branch's merge queue.
    Queued,
    /// Fewer approvals than required; `default_reviewers` when they must come from the
    /// repository's default reviewers.
    Approvals {
        required: Option<u32>,
        current: Option<u32>,
        default_reviewers: bool,
    },
    /// Fewer passing builds than required, or one failing or running.
    Builds {
        required: Option<u32>,
        current: Option<u32>,
    },
    OpenTasks,
    ChangesRequested,
    /// Too far behind the base branch.
    Behind {
        maximum: Option<u32>,
        current: Option<u32>,
    },
    /// A check the forge or an app runs that hoshi has no name for; `name` when it gave one.
    Other {
        name: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestLabel {
    pub name: String,
    /// Hex without `#`, as the forge stores it.
    pub color: String,
}

/// What happened on a pull request, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TimelineItem {
    Comment {
        /// The forge's own id, as on review comments; empty where hoshi neither edits nor
        /// deletes it, and in reads saved before hoshi kept it.
        #[serde(default)]
        id: String,
        author: Option<String>,
        body: String,
        created_at: String,
        url: String,
        /// The people `body` mentions, as it names them; empty where the forge doesn't say.
        #[serde(default)]
        mentions: Vec<String>,
    },
    Review {
        author: Option<String>,
        state: ReviewState,
        body: String,
        created_at: String,
        url: String,
    },
    Commit {
        sha: String,
        message: String,
        author: Option<String>,
        created_at: String,
        url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
    /// Moves the base branch up to the head without a commit of its own; Bitbucket only.
    FastForward,
}

/// Whether the forge would merge the pull request as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mergeability {
    Mergeable,
    Conflicting,
    /// Still being computed by the forge, or blocked by rules it does not explain.
    Unknown,
}

/// A change the user asks the forge to make to a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PullRequestAction {
    Merge {
        method: MergeMethod,
    },
    /// Closes or reopens it.
    SetOpen {
        open: bool,
    },
    SetDraft {
        draft: bool,
    },
    Edit {
        title: String,
        /// `None` leaves the description as it is.
        body: Option<String>,
    },
    /// By [`ReviewerCandidate::id`].
    RequestReviewers {
        ids: Vec<String>,
    },
    /// By name, or by [`ReviewerCandidate::id`] on Bitbucket.
    RemoveReviewers {
        names: Vec<String>,
    },
    AddLabels {
        names: Vec<String>,
    },
    RemoveLabel {
        name: String,
    },
    Comment {
        body: String,
    },
    ReplyToThread {
        thread_id: String,
        body: String,
    },
    /// Comments on a line of the diff: at once, or once the review is submitted when
    /// `pending`.
    CommentOnLine {
        place: DiffPlace,
        body: String,
        pending: bool,
    },
    /// Replies to a thread once the review is submitted.
    DraftReply {
        thread_id: String,
        body: String,
    },
    /// Publishes the pending comments, then `body` when it says something, with the vote.
    SubmitReview {
        verdict: ReviewVerdict,
        body: String,
    },
    /// Deletes the pending comments the user saw, by id; one written since stays.
    DiscardReview {
        comments: Vec<String>,
    },
    SetThreadResolved {
        thread_id: String,
        resolved: bool,
    },
    EditComment {
        comment_id: String,
        body: String,
    },
    DeleteComment {
        comment_id: String,
    },
    /// Adds a task, under comment `comment_id` when one is given.
    CreateTask {
        body: String,
        comment_id: Option<String>,
    },
    SetTaskResolved {
        task_id: String,
        resolved: bool,
    },
    DeleteTask {
        task_id: String,
    },
    /// Approves, or takes the signed-in account's approval back.
    SetApproved {
        approved: bool,
    },
    /// Asks for changes, or takes that request back.
    SetChangesRequested {
        requested: bool,
    },
}

/// What the side panel shows of a pull request, read on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDetail {
    /// What the forge lets hoshi change; older cached details predate it and are GitHub's.
    #[serde(default = "PullRequestSupport::github")]
    pub supports: PullRequestSupport,
    /// The forge's own id, needed by some actions.
    pub forge_id: String,
    /// `owner/name` or the forge's equivalent.
    pub repository: String,
    pub mergeability: Mergeability,
    /// The merge methods the repository allows.
    pub merge_methods: Vec<MergeMethod>,
    /// The signed-in account may edit it: title, labels, reviewers, state.
    pub can_edit: bool,
    /// Markdown.
    pub body: String,
    pub changed_files: u32,
    pub reviewers: Vec<Reviewer>,
    /// Who voted without being asked to review, which Bitbucket keeps apart from its
    /// reviewers.
    #[serde(default)]
    pub voters: Vec<Reviewer>,
    pub labels: Vec<PullRequestLabel>,
    pub checks: Vec<PullRequestCheck>,
    pub review_threads: Vec<ReviewThread>,
    /// The viewer's review so far, oldest first.
    #[serde(default)]
    pub pending_comments: Vec<PendingComment>,
    pub timeline: Vec<TimelineItem>,
    #[serde(default)]
    pub tasks: Vec<PullRequestTask>,
    /// What the forge says holds a merge back now, beyond draft state; empty when it
    /// doesn't say.
    #[serde(default)]
    pub merge_blockers: Vec<MergeBlocker>,
}

impl PullRequestAction {
    /// A switch or a removal, shown made the moment it is asked for; what carries typed
    /// text shows once the forge took it, and what only the forge works out, like a merge,
    /// once it is read again.
    pub fn shows_at_once(&self) -> bool {
        matches!(
            self,
            Self::SetThreadResolved { .. }
                | Self::DeleteComment { .. }
                | Self::SetTaskResolved { .. }
                | Self::DeleteTask { .. }
                | Self::SetApproved { .. }
                | Self::SetChangesRequested { .. }
                | Self::RemoveReviewers { .. }
                | Self::RemoveLabel { .. }
        )
    }
}

impl PullRequestDetail {
    /// The detail as it reads once the forge makes `action`, shown before it says so.
    /// `viewer` makes it at `now`; what it adds has no forge id yet. A change only the forge
    /// can work out, such as a merge, leaves it as it is.
    pub fn expect(&mut self, action: &PullRequestAction, viewer: Option<&str>, now: &str) {
        let before = self.reasons();
        match action {
            PullRequestAction::Edit { body, .. } => {
                if let Some(body) = body {
                    self.body = body.clone();
                }
            }
            PullRequestAction::RemoveReviewers { names } => self.reviewers.retain(|reviewer| {
                !names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&reviewer.name))
            }),
            PullRequestAction::RemoveLabel { name } => {
                self.labels.retain(|label| label.name != *name)
            }
            PullRequestAction::ReplyToThread { thread_id, body } => {
                if let Some(thread) = self.thread(thread_id) {
                    let posted = thread.comments.iter().any(|comment| {
                        comment.body.trim() == body.trim()
                            && same_person(comment.author.as_deref(), viewer)
                    });
                    if !posted {
                        thread.comments.push(ReviewComment {
                            id: String::new(),
                            author: viewer.map(str::to_owned),
                            body: body.clone(),
                            created_at: now.to_owned(),
                            url: String::new(),
                            source: String::new(),
                            mentions: Vec::new(),
                        });
                    }
                }
            }
            PullRequestAction::SetThreadResolved {
                thread_id,
                resolved,
            } => {
                if let Some(thread) = self.thread(thread_id) {
                    thread.resolved = *resolved;
                }
            }
            PullRequestAction::EditComment { comment_id, body } => {
                for comment in &mut self.pending_comments {
                    if !comment.id.is_empty() && comment.id == *comment_id {
                        comment.body = body.clone();
                    }
                }
                for thread in &mut self.review_threads {
                    for comment in &mut thread.comments {
                        if !comment.id.is_empty() && comment.id == *comment_id {
                            comment.body = body.clone();
                            comment.source = String::new();
                            comment.mentions = Vec::new();
                        }
                    }
                }
                for item in &mut self.timeline {
                    if let TimelineItem::Comment {
                        id,
                        body: said,
                        mentions,
                        ..
                    } = item
                        && !id.is_empty()
                        && id == comment_id
                    {
                        *said = body.clone();
                        mentions.clear();
                    }
                }
            }
            PullRequestAction::CommentOnLine {
                place,
                body,
                pending: true,
            } => self.draft(PendingComment {
                id: String::new(),
                thread_id: None,
                path: Some(place.path.clone()),
                line: Some(place.line),
                side: place.side,
                body: body.clone(),
            }),
            PullRequestAction::CommentOnLine {
                place,
                body,
                pending: false,
            } => {
                let posted = self.review_threads.iter().any(|thread| {
                    thread.path.as_ref() == Some(&place.path)
                        && thread.line == Some(place.line)
                        && thread.side == place.side
                        && thread.comments.first().is_some_and(|comment| {
                            comment.body.trim() == body.trim()
                                && same_person(comment.author.as_deref(), viewer)
                        })
                });
                if !posted {
                    self.review_threads.push(ReviewThread {
                        id: String::new(),
                        path: Some(place.path.clone()),
                        line: Some(place.line),
                        side: place.side,
                        resolved: false,
                        comments: vec![ReviewComment {
                            id: String::new(),
                            author: viewer.map(str::to_owned),
                            body: body.clone(),
                            created_at: now.to_owned(),
                            url: String::new(),
                            source: String::new(),
                            mentions: Vec::new(),
                        }],
                    });
                }
            }
            PullRequestAction::DraftReply { thread_id, body } => {
                let thread = self
                    .thread(thread_id)
                    .map(|thread| (thread.path.clone(), thread.line, thread.side));
                let (path, line, side) = thread.unwrap_or_default();
                self.draft(PendingComment {
                    id: String::new(),
                    thread_id: Some(thread_id.clone()),
                    path,
                    line,
                    side,
                    body: body.clone(),
                })
            }
            PullRequestAction::SubmitReview { .. } => self.pending_comments.clear(),
            PullRequestAction::DiscardReview { comments } => self
                .pending_comments
                .retain(|comment| !comments.contains(&comment.id)),
            PullRequestAction::DeleteComment { comment_id } => {
                self.pending_comments
                    .retain(|comment| comment.id.is_empty() || comment.id != *comment_id);
                for thread in &mut self.review_threads {
                    thread
                        .comments
                        .retain(|comment| comment.id.is_empty() || comment.id != *comment_id);
                }
                self.review_threads
                    .retain(|thread| !thread.comments.is_empty());
                self.timeline.retain(|item| {
                    !matches!(item, TimelineItem::Comment { id, .. } if !id.is_empty() && id == comment_id)
                });
            }
            PullRequestAction::CreateTask { body, comment_id } => {
                let posted = self.tasks.iter().any(|task| {
                    task.body.trim() == body.trim()
                        && same_person(task.author.as_deref(), viewer)
                        && task.comment_id == *comment_id
                });
                if !posted {
                    self.tasks.push(PullRequestTask {
                        id: String::new(),
                        body: body.clone(),
                        resolved: false,
                        author: viewer.map(str::to_owned),
                        comment_id: comment_id.clone(),
                        created_at: now.to_owned(),
                    })
                }
            }
            PullRequestAction::SetTaskResolved { task_id, resolved } => {
                for task in &mut self.tasks {
                    if !task.id.is_empty() && task.id == *task_id {
                        task.resolved = *resolved;
                    }
                }
            }
            PullRequestAction::DeleteTask { task_id } => {
                self.tasks
                    .retain(|task| task.id.is_empty() || task.id != *task_id);
            }
            PullRequestAction::SetApproved { approved } => {
                self.vote(viewer, ReviewState::Approved, *approved)
            }
            PullRequestAction::SetChangesRequested { requested } => {
                self.vote(viewer, ReviewState::ChangesRequested, *requested)
            }
            PullRequestAction::Merge { .. }
            | PullRequestAction::SetOpen { .. }
            | PullRequestAction::SetDraft { .. }
            | PullRequestAction::RequestReviewers { .. }
            | PullRequestAction::AddLabels { .. }
            | PullRequestAction::Comment { .. } => {}
        }
        let now = self.reasons();
        self.merge_blockers
            .retain(|blocker| !lifted(blocker, before, now));
    }

    /// The blockers `read` reported that still hold on this detail, which is `read` with
    /// changes expected on it.
    pub fn keep_blockers(&mut self, read: &PullRequestDetail) {
        let (before, now) = (read.reasons(), self.reasons());
        for blocker in &read.merge_blockers {
            if !self.merge_blockers.contains(blocker) && !lifted(blocker, before, now) {
                self.merge_blockers.push(blocker.clone());
            }
        }
    }

    /// What blockers rest on: a task is open, someone asks for changes.
    fn reasons(&self) -> Reasons {
        Reasons {
            open_tasks: self.tasks.iter().any(|task| !task.resolved),
            changes_requested: self
                .votes()
                .any(|vote| vote.state == ReviewState::ChangesRequested),
        }
    }

    fn draft(&mut self, comment: PendingComment) {
        let known = self.pending_comments.iter().any(|each| {
            each.body.trim() == comment.body.trim()
                && each.thread_id == comment.thread_id
                && (&each.path, each.line, each.side) == (&comment.path, comment.line, comment.side)
        });
        if !known {
            self.pending_comments.push(comment);
        }
    }

    fn thread(&mut self, id: &str) -> Option<&mut ReviewThread> {
        self.review_threads
            .iter_mut()
            .find(|thread| thread.id == id)
    }

    /// Each vote cast: the reviewers' and the others'.
    pub fn votes(&self) -> impl Iterator<Item = &Reviewer> {
        self.reviewers.iter().chain(&self.voters)
    }

    /// The viewer's vote set to `state`, or taken back: a reviewer's to a plain request,
    /// anyone else's away.
    fn vote(&mut self, viewer: Option<&str>, state: ReviewState, cast: bool) {
        let Some(viewer) = viewer else { return };
        let named = |reviewer: &Reviewer| reviewer.name.eq_ignore_ascii_case(viewer);
        if let Some(reviewer) = self.reviewers.iter_mut().find(|reviewer| named(reviewer)) {
            if cast {
                reviewer.state = state;
            } else if reviewer.state == state {
                reviewer.state = ReviewState::Requested;
            }
            return;
        }
        let voted = self.voters.iter().position(named);
        match (voted, cast) {
            (Some(index), true) => self.voters[index].state = state,
            (Some(index), false) if self.voters[index].state == state => {
                self.voters.remove(index);
            }
            (None, true) => self.voters.push(Reviewer {
                name: viewer.to_owned(),
                state,
            }),
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Reasons {
    open_tasks: bool,
    changes_requested: bool,
}

/// Whether `blocker` lost the reason it rested on.
fn lifted(blocker: &MergeBlocker, before: Reasons, now: Reasons) -> bool {
    match blocker {
        MergeBlocker::OpenTasks => before.open_tasks && !now.open_tasks,
        MergeBlocker::ChangesRequested => before.changes_requested && !now.changes_requested,
        _ => false,
    }
}

fn same_person(author: Option<&str>, viewer: Option<&str>) -> bool {
    match (author, viewer) {
        (Some(author), Some(viewer)) => author.eq_ignore_ascii_case(viewer),
        (author, viewer) => author == viewer,
    }
}

/// The account a forge is signed in with; `None` when it is not signed in.
/// Parts of a pull request some forges have and others don't.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestSupport {
    pub labels: bool,
    /// Moving it in and out of draft.
    pub draft: bool,
    /// Reopening it once closed.
    pub reopen: bool,
    #[serde(default)]
    pub tasks: bool,
    /// Editing and deleting the signed-in account's comments.
    #[serde(default)]
    pub edit_comments: bool,
    /// Approving and asking for changes, and taking either back.
    #[serde(default)]
    pub votes: bool,
    /// Commenting at once while a review has pending comments.
    #[serde(default)]
    pub comments_beside_review: bool,
}

impl PullRequestSupport {
    /// GitHub's.
    pub fn github() -> Self {
        Self {
            labels: true,
            draft: true,
            reopen: true,
            tasks: false,
            edit_comments: false,
            votes: false,
            comments_beside_review: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeAccount {
    pub forge: ForgeKind,
    pub login: Option<String>,
}

/// A fresh read of a thread's pull request detail; `None` when the read failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPullRequestDetail {
    pub thread_id: String,
    pub detail: Option<PullRequestDetail>,
}

/// The pull request of a thread's branch; `None` when the branch has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPullRequest {
    pub thread_id: String,
    pub pull_request: Option<PullRequest>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_detail() -> PullRequestDetail {
        PullRequestDetail {
            supports: PullRequestSupport::github(),
            forge_id: "1".into(),
            repository: "acme/shop".into(),
            mergeability: Mergeability::Mergeable,
            merge_methods: Vec::new(),
            can_edit: true,
            body: String::new(),
            changed_files: 0,
            reviewers: Vec::new(),
            voters: Vec::new(),
            labels: Vec::new(),
            checks: Vec::new(),
            review_threads: vec![ReviewThread {
                id: "t1".into(),
                path: None,
                line: None,
                side: DiffSide::New,
                resolved: false,
                comments: vec![ReviewComment {
                    id: "c1".into(),
                    author: Some("ana".into()),
                    body: "Old".into(),
                    created_at: "2026-11-01T00:00:00Z".into(),
                    url: String::new(),
                    source: String::new(),
                    mentions: Vec::new(),
                }],
            }],
            timeline: Vec::new(),
            tasks: vec![PullRequestTask {
                id: "7".into(),
                body: "Add a test".into(),
                resolved: false,
                author: Some("ana".into()),
                comment_id: None,
                created_at: "2026-11-01T00:00:00Z".into(),
            }],
            pending_comments: Vec::new(),
            merge_blockers: Vec::new(),
        }
    }

    #[test]
    fn a_change_shows_as_the_forge_will_make_it() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        let me = Some("Ana");
        detail.expect(
            &PullRequestAction::SetTaskResolved {
                task_id: "7".into(),
                resolved: true,
            },
            me,
            now,
        );
        assert!(detail.tasks[0].resolved);
        detail.expect(
            &PullRequestAction::CreateTask {
                body: "Bump it".into(),
                comment_id: None,
            },
            me,
            now,
        );
        assert_eq!(
            (detail.tasks[1].id.as_str(), detail.tasks[1].body.as_str()),
            ("", "Bump it")
        );
        detail.expect(
            &PullRequestAction::DeleteTask {
                task_id: "7".into(),
            },
            me,
            now,
        );
        assert_eq!(detail.tasks.len(), 1);

        detail.expect(
            &PullRequestAction::EditComment {
                comment_id: "c1".into(),
                body: "New".into(),
            },
            me,
            now,
        );
        detail.expect(
            &PullRequestAction::ReplyToThread {
                thread_id: "t1".into(),
                body: "Done".into(),
            },
            me,
            now,
        );
        detail.expect(
            &PullRequestAction::SetThreadResolved {
                thread_id: "t1".into(),
                resolved: true,
            },
            me,
            now,
        );
        let thread = &detail.review_threads[0];
        assert!(thread.resolved);
        let bodies: Vec<_> = thread.comments.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, ["New", "Done"]);
        detail.expect(
            &PullRequestAction::DeleteComment {
                comment_id: "c1".into(),
            },
            me,
            now,
        );
        assert_eq!(detail.review_threads[0].comments.len(), 1);
    }

    #[test]
    fn a_change_reaches_the_timeline_and_the_merge_rules_and_lands_once() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        detail.review_threads[0].comments[0].url = "https://forge/c1".into();
        detail.timeline = vec![TimelineItem::Comment {
            id: "c1".into(),
            author: Some("ana".into()),
            body: "Old".into(),
            created_at: now.into(),
            url: "https://forge/c1".into(),
            mentions: Vec::new(),
        }];
        detail.merge_blockers = vec![MergeBlocker::OpenTasks, MergeBlocker::ChangesRequested];
        detail.voters = vec![Reviewer {
            name: "ana".into(),
            state: ReviewState::ChangesRequested,
        }];
        detail.review_threads[0].comments[0].mentions = vec!["Bo".into()];
        let edit = PullRequestAction::EditComment {
            comment_id: "c1".into(),
            body: "New".into(),
        };
        detail.expect(&edit, Some("ana"), now);
        assert!(matches!(&detail.timeline[0], TimelineItem::Comment { body, .. } if body == "New"));
        assert!(
            detail.review_threads[0].comments[0].mentions.is_empty(),
            "the new words name nobody until read"
        );
        let delete = PullRequestAction::DeleteComment {
            comment_id: "c1".into(),
        };
        detail.expect(&delete, Some("ana"), now);
        assert!(detail.timeline.is_empty());

        let done = PullRequestAction::SetTaskResolved {
            task_id: "7".into(),
            resolved: true,
        };
        detail.expect(&done, Some("ana"), now);
        assert_eq!(detail.merge_blockers, [MergeBlocker::ChangesRequested]);
        let withdraw = PullRequestAction::SetChangesRequested { requested: false };
        detail.expect(&withdraw, Some("ana"), now);
        assert!(detail.merge_blockers.is_empty());

        let create = PullRequestAction::CreateTask {
            body: "Bump it".into(),
            comment_id: None,
        };
        detail.expect(&create, Some("ana"), now);
        detail.expect(&create, Some("ana"), now);
        assert_eq!(
            detail.tasks.len(),
            2,
            "a task the read has already is not added twice"
        );
        let on_a_comment = PullRequestAction::CreateTask {
            body: "Bump it".into(),
            comment_id: Some("c9".into()),
        };
        detail.expect(&on_a_comment, Some("ana"), now);
        assert_eq!(detail.tasks.len(), 3, "the same words on another comment");
    }

    #[test]
    fn a_blocker_holds_while_its_reason_does() {
        let read = PullRequestDetail {
            pending_comments: Vec::new(),
            merge_blockers: vec![MergeBlocker::OpenTasks, MergeBlocker::ChangesRequested],
            ..bare_detail()
        };
        let now = "2026-11-02T00:00:00Z";
        let toggle = |resolved| PullRequestAction::SetTaskResolved {
            task_id: "7".into(),
            resolved,
        };
        let mut shown = read.clone();
        shown.expect(&toggle(true), Some("ana"), now);
        assert_eq!(shown.merge_blockers, [MergeBlocker::ChangesRequested]);
        shown.expect(&toggle(false), Some("ana"), now);
        shown.keep_blockers(&read);
        assert!(
            shown.merge_blockers.contains(&MergeBlocker::OpenTasks),
            "a reopened task holds the merge again"
        );

        let mut shown = read.clone();
        shown.expect(
            &PullRequestAction::SetApproved { approved: true },
            None,
            now,
        );
        shown.expect(
            &PullRequestAction::SetChangesRequested { requested: false },
            Some("ana"),
            now,
        );
        assert!(
            shown
                .merge_blockers
                .contains(&MergeBlocker::ChangesRequested),
            "a request for changes nobody is known for stays"
        );
    }

    #[test]
    fn the_same_words_on_both_sides_of_a_line_are_two_comments() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        for pending in [false, true] {
            for side in [DiffSide::Old, DiffSide::New, DiffSide::New] {
                let comment = PullRequestAction::CommentOnLine {
                    place: DiffPlace {
                        path: "b.rs".into(),
                        line: 7,
                        side,
                    },
                    body: "Why?".into(),
                    pending,
                };
                detail.expect(&comment, Some("ana"), now);
            }
        }
        let on_line = |path: &Option<String>| path.as_deref() == Some("b.rs");
        let threads = detail.review_threads.iter();
        assert_eq!(threads.filter(|each| on_line(&each.path)).count(), 2);
        assert_eq!(detail.pending_comments.len(), 2);
    }

    #[test]
    fn discarding_only_drops_the_comments_seen() {
        let pending = |id: &str| PendingComment {
            id: id.into(),
            thread_id: None,
            path: None,
            line: None,
            side: DiffSide::New,
            body: id.into(),
        };
        let mut detail = PullRequestDetail {
            pending_comments: vec![pending("1"), pending("2")],
            ..bare_detail()
        };
        let discard = PullRequestAction::DiscardReview {
            comments: vec!["1".into()],
        };
        detail.expect(&discard, Some("ana"), "2026-11-02T00:00:00Z");
        assert_eq!(detail.pending_comments, [pending("2")]);
    }

    #[test]
    fn a_vote_is_cast_and_taken_back_by_the_viewer() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        let approve = |approved| PullRequestAction::SetApproved { approved };
        detail.reviewers = vec![Reviewer {
            name: "bo".into(),
            state: ReviewState::Requested,
        }];
        detail.expect(&approve(true), Some("bo"), now);
        assert_eq!(detail.reviewers[0].state, ReviewState::Approved);
        detail.expect(
            &PullRequestAction::SetChangesRequested { requested: false },
            Some("bo"),
            now,
        );
        assert_eq!(detail.reviewers[0].state, ReviewState::Approved);
        detail.expect(&approve(false), Some("Bo"), now);
        assert_eq!(detail.reviewers[0].state, ReviewState::Requested);

        detail.expect(&approve(true), Some("ana"), now);
        assert_eq!(detail.reviewers.len(), 1, "a vote doesn't make a reviewer");
        assert_eq!(
            detail.voters,
            [Reviewer {
                name: "ana".into(),
                state: ReviewState::Approved
            }]
        );
        detail.expect(&approve(false), Some("ana"), now);
        assert!(detail.voters.is_empty());
        detail.expect(&approve(true), None, now);
        assert!(detail.voters.is_empty());

        detail.expect(
            &PullRequestAction::SetChangesRequested { requested: true },
            Some("bo"),
            now,
        );
        detail.merge_blockers = vec![MergeBlocker::ChangesRequested];
        detail.expect(&approve(true), Some("bo"), now);
        assert!(
            detail.merge_blockers.is_empty(),
            "approving replaces the only request for changes"
        );
    }

    #[test]
    fn a_removal_or_an_edit_shows_and_a_shared_link_is_left_alone() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        let me = Some("ana");
        detail.reviewers = ["bo", "cy"]
            .map(|name| Reviewer {
                name: name.into(),
                state: ReviewState::Requested,
            })
            .into();
        detail.labels = vec![PullRequestLabel {
            name: "bug".into(),
            color: "ff0000".into(),
        }];
        detail.expect(
            &PullRequestAction::RemoveReviewers {
                names: vec!["Bo".into()],
            },
            me,
            now,
        );
        detail.expect(
            &PullRequestAction::RemoveLabel { name: "bug".into() },
            me,
            now,
        );
        detail.expect(
            &PullRequestAction::Edit {
                title: "Title".into(),
                body: Some("New body".into()),
            },
            me,
            now,
        );
        assert_eq!(detail.reviewers.len(), 1);
        assert_eq!(detail.reviewers[0].name, "cy");
        assert!(detail.labels.is_empty());
        assert_eq!(detail.body, "New body");

        detail.expect(
            &PullRequestAction::ReplyToThread {
                thread_id: "t1".into(),
                body: "Old\n".into(),
            },
            me,
            now,
        );
        assert_eq!(
            detail.review_threads[0].comments.len(),
            1,
            "a reply the read has already, spaces aside, is not added twice"
        );

        let shared = "https://forge/pull/1";
        let mut on_code = detail.review_threads[0].clone();
        on_code.id = "t2".into();
        on_code.path = Some("src/a.rs".into());
        on_code.comments[0].id = "c2".into();
        detail.review_threads.push(on_code);
        for thread in &mut detail.review_threads {
            thread.comments[0].url = shared.into();
        }
        let said = |id: &str, body: &str| TimelineItem::Comment {
            id: id.into(),
            author: Some("ana".into()),
            body: body.into(),
            created_at: now.into(),
            url: shared.into(),
            mentions: Vec::new(),
        };
        detail.timeline = vec![said("c1", "Old"), said("n1", "A note of the author's")];
        let delete = |id: &str| PullRequestAction::DeleteComment {
            comment_id: id.into(),
        };
        detail.expect(&delete("c2"), me, now);
        assert_eq!(
            detail.timeline.len(),
            2,
            "a comment on code leaves the timeline alone, whatever link it shares"
        );
        detail.expect(&delete("c1"), me, now);
        assert!(
            matches!(&detail.timeline[..], [TimelineItem::Comment { id, .. }] if id == "n1"),
            "only the deleted comment leaves the timeline"
        );
        assert!(
            detail.review_threads.is_empty(),
            "a thread without comments is gone"
        );
    }

    #[test]
    fn a_change_without_an_id_leaves_what_the_forge_has_not_named_alone() {
        let mut detail = bare_detail();
        let now = "2026-11-02T00:00:00Z";
        let me = Some("ana");
        detail.expect(
            &PullRequestAction::ReplyToThread {
                thread_id: "t1".into(),
                body: "On its way".into(),
            },
            me,
            now,
        );
        detail.expect(
            &PullRequestAction::CreateTask {
                body: "Rename it".into(),
                comment_id: None,
            },
            me,
            now,
        );
        let comments = detail.review_threads[0].comments.len();
        for action in [
            PullRequestAction::EditComment {
                comment_id: String::new(),
                body: "Changed".into(),
            },
            PullRequestAction::DeleteComment {
                comment_id: String::new(),
            },
            PullRequestAction::SetTaskResolved {
                task_id: String::new(),
                resolved: true,
            },
            PullRequestAction::DeleteTask {
                task_id: String::new(),
            },
        ] {
            detail.expect(&action, me, now);
        }
        let thread = &detail.review_threads[0];
        assert_eq!(thread.comments.len(), comments);
        assert_eq!(thread.comments[comments - 1].body, "On its way");
        assert!(
            detail
                .tasks
                .iter()
                .any(|task| task.body == "Rename it" && !task.resolved)
        );
    }

    fn action(by: &str, ask: ReviewAsk, at: &str) -> ReviewAction {
        ReviewAction {
            by: by.into(),
            ask,
            at: at.into(),
        }
    }

    #[test]
    fn reads_timestamps_in_any_offset() {
        assert_eq!(timestamp_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            timestamp_millis("2026-11-11T12:00:00Z"),
            timestamp_millis("2026-11-11T09:00:00.000000-03:00")
        );
        assert_eq!(
            timestamp_millis("2026-11-11T12:00:00.250+00:00"),
            timestamp_millis("2026-11-11T12:00:00Z").map(|at| at + 250)
        );
        assert_eq!(timestamp_millis("2026-11-11"), None);
    }

    #[test]
    fn a_request_for_changes_waits_on_the_author_until_they_answer() {
        let ask = action(
            "gabriel",
            ReviewAsk::ChangesRequested,
            "2026-11-10T10:00:00.123+00:00",
        );
        let reviewers = ["gabriel".to_owned()];

        assert_eq!(
            ReviewTurn::of(Some("ana"), std::slice::from_ref(&ask), &reviewers, &[]),
            Some(ReviewTurn::Author {
                by: "gabriel".into(),
                ask: ReviewAsk::ChangesRequested,
                at: ask.at.clone(),
            })
        );

        let reply = action("Ana", ReviewAsk::Comment, "2026-11-10T08:00:00-03:00");
        assert_eq!(
            ReviewTurn::of(Some("ana"), &[ask, reply.clone()], &reviewers, &[]),
            Some(ReviewTurn::Reviewers {
                waiting_on: vec!["gabriel".into()],
                replied_at: reply.at,
            })
        );
    }

    #[test]
    fn a_later_comment_from_anyone_else_passes_the_turn_back() {
        let actions = [
            action("ana", ReviewAsk::Comment, "2026-11-10T10:00:00Z"),
            action("luis", ReviewAsk::Comment, "2026-11-10T11:00:00Z"),
        ];
        assert_eq!(
            ReviewTurn::of(Some("ana"), &actions, &[], &[]),
            Some(ReviewTurn::Author {
                by: "luis".into(),
                ask: ReviewAsk::Comment,
                at: "2026-11-10T11:00:00Z".into(),
            })
        );
    }

    #[test]
    fn an_unanswered_request_for_changes_outranks_later_comments() {
        let actions = [
            action("ana", ReviewAsk::Comment, "2026-11-10T09:00:00Z"),
            action("luis", ReviewAsk::ChangesRequested, "2026-11-10T10:00:00Z"),
            action("luis", ReviewAsk::Comment, "2026-11-10T10:00:01Z"),
        ];
        assert_eq!(
            ReviewTurn::of(Some("ana"), &actions, &["luis".to_owned()], &[]),
            Some(ReviewTurn::Author {
                by: "luis".into(),
                ask: ReviewAsk::ChangesRequested,
                at: "2026-11-10T10:00:00Z".into(),
            })
        );
    }

    #[test]
    fn an_approval_settles_what_its_reviewer_asked_before() {
        let actions = [
            action("ana", ReviewAsk::Comment, "2026-11-10T09:00:00Z"),
            action("luis", ReviewAsk::Comment, "2026-11-10T10:00:00Z"),
            action("eva", ReviewAsk::Comment, "2026-11-10T10:30:00Z"),
        ];
        let luis = [ReviewApproval {
            by: "luis".into(),
            at: "2026-11-10T11:00:00Z".into(),
        }];
        assert_eq!(ReviewTurn::of(Some("ana"), &actions[..2], &[], &luis), None);
        assert_eq!(
            ReviewTurn::of(Some("ana"), &actions, &[], &luis),
            Some(ReviewTurn::Author {
                by: "eva".into(),
                ask: ReviewAsk::Comment,
                at: "2026-11-10T10:30:00Z".into(),
            })
        );
    }

    #[test]
    fn no_turn_until_someone_else_speaks() {
        let mine = [action("ana", ReviewAsk::Comment, "2026-11-10T10:00:00Z")];
        assert_eq!(ReviewTurn::of(Some("ana"), &mine, &[], &[]), None);
        assert_eq!(ReviewTurn::of(None, &mine, &[], &[]), None);
    }
}
