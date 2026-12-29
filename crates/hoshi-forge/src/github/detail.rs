//! The detail view of a pull request: description, people, checks, timeline and files.

use super::runs;
use crate::{ForgeError, PullRequestFile};
use hoshi_core::{
    ChecksState, DiffFile, DiffFileStatus, DiffSide, MergeMethod, Mergeability, PendingComment,
    PullRequestCheck, PullRequestDetail, PullRequestLabel, PullRequestSupport, ReviewComment,
    ReviewState, ReviewThread, Reviewer, TimelineItem,
};
use serde::Deserialize;

/// Everything but the activity, which [`ACTIVITY_QUERY`] reads at the same time.
pub(super) const CORE_QUERY: &str = concat!(
    "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
    pullRequest(number: $number) {
      id body changedFiles mergeable viewerCanUpdate
      reviewRequests(first: 20) { nodes { requestedReviewer {
        __typename
        ... on User { login }
        ... on Bot { login }
        ... on Mannequin { login }
        ... on Team { name }
      } } }
      latestReviews(first: 20) { nodes { author { login } state } }
      labels(first: 20) { nodes { name color } }
      commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 100) { nodes {
        __typename
        ... on CheckRun { name status conclusion detailsUrl }
        ... on StatusContext { context state targetUrl }
      } } } ",
    commit_runs_field!(),
    " } } }
    }
  }
}"
);

/// The timeline and review threads, the slowest part, read in parallel with [`CORE_QUERY`].
pub(super) const ACTIVITY_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      timelineItems(last: 100, itemTypes: [ISSUE_COMMENT, PULL_REQUEST_REVIEW, PULL_REQUEST_COMMIT]) {
        nodes {
          __typename
          ... on IssueComment { author { login } body createdAt url }
          ... on PullRequestReview { author { login } state body submittedAt url }
          ... on PullRequestCommit {
            url
            commit { abbreviatedOid messageHeadline committedDate author { name user { login } } }
          }
        }
      }
      reviews(first: 1, states: [PENDING]) { nodes {
        comments(first: 100) { nodes { id body path line replyTo { id } } }
      } }
      reviewThreads(first: 100) { nodes {
        id isResolved path line diffSide
        comments(first: 50) { nodes { id state author { login } body createdAt url } }
        latest: comments(last: 1) { nodes { id state author { login } body createdAt url } }
      } }
    }
  }
}";

#[derive(Deserialize)]
pub(super) struct DetailData {
    repository: Option<Repository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    name_with_owner: String,
    merge_commit_allowed: bool,
    squash_merge_allowed: bool,
    rebase_merge_allowed: bool,
    pull_request: Option<DetailPullRequest>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

impl<T> Default for Nodes<T> {
    fn default() -> Self {
        Self { nodes: Vec::new() }
    }
}

#[derive(Deserialize)]
pub(super) struct ActivityData {
    repository: Option<ActivityRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityRepository {
    pull_request: Option<ActivityPullRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityPullRequest {
    timeline_items: Nodes<TimelineNode>,
    #[serde(default)]
    reviews: Nodes<PendingReview>,
    review_threads: Nodes<ThreadNode>,
}

/// The viewer's unfinished review, whose comments a long thread's page can leave out.
#[derive(Deserialize)]
struct PendingReview {
    comments: Nodes<Draft>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Draft {
    id: String,
    body: String,
    path: Option<String>,
    line: Option<u32>,
    reply_to: Option<Answered>,
}

#[derive(Deserialize)]
struct Answered {
    id: String,
}

/// Puts the activity read by [`ACTIVITY_QUERY`] into the rest of the detail.
pub(super) fn with_activity(mut core: DetailData, activity: ActivityData) -> DetailData {
    let activity = activity
        .repository
        .and_then(|repository| repository.pull_request);
    let pull_request = core
        .repository
        .as_mut()
        .and_then(|repository| repository.pull_request.as_mut());
    if let (Some(pull_request), Some(activity)) = (pull_request, activity) {
        pull_request.timeline_items = activity.timeline_items;
        pull_request.pending_reviews = activity.reviews;
        pull_request.review_threads = activity.review_threads;
    }
    core
}

#[derive(Deserialize)]
struct Author {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetailPullRequest {
    id: String,
    body: String,
    changed_files: u32,
    mergeable: String,
    viewer_can_update: bool,
    review_requests: Nodes<ReviewRequest>,
    latest_reviews: Nodes<LatestReview>,
    labels: Nodes<Label>,
    #[serde(default)]
    timeline_items: Nodes<TimelineNode>,
    commits: Nodes<CommitNode>,
    #[serde(default)]
    pending_reviews: Nodes<PendingReview>,
    #[serde(default)]
    review_threads: Nodes<ThreadNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewRequest {
    requested_reviewer: Option<RequestedReviewer>,
}

/// A user, bot or mannequin has a `login`; a team has a `name`.
#[derive(Deserialize)]
struct RequestedReviewer {
    login: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct LatestReview {
    author: Option<Author>,
    state: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
    color: String,
}

/// One of `IssueComment`, `PullRequestReview` or `PullRequestCommit`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineNode {
    #[serde(rename = "__typename")]
    typename: String,
    author: Option<Author>,
    body: Option<String>,
    created_at: Option<String>,
    submitted_at: Option<String>,
    state: Option<String>,
    url: Option<String>,
    commit: Option<TimelineCommit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineCommit {
    abbreviated_oid: String,
    message_headline: String,
    committed_date: String,
    author: Option<GitActor>,
}

#[derive(Deserialize)]
struct GitActor {
    name: Option<String>,
    user: Option<Author>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    status_check_rollup: Option<Rollup>,
    check_suites: Option<runs::Suites>,
}

#[derive(Deserialize)]
struct Rollup {
    contexts: Nodes<CheckContext>,
}

/// A `CheckRun` (GitHub Actions and apps) or a `StatusContext` (the older status API).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckContext {
    #[serde(rename = "__typename")]
    typename: String,
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
    context: Option<String>,
    state: Option<String>,
    target_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadNode {
    id: String,
    is_resolved: bool,
    path: String,
    line: Option<u32>,
    diff_side: Option<String>,
    comments: Nodes<CommentNode>,
    latest: Option<Nodes<CommentNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    #[serde(default)]
    id: String,
    /// `PENDING` in the viewer's unfinished review, else `SUBMITTED`.
    state: Option<String>,
    author: Option<Author>,
    body: String,
    created_at: String,
    url: String,
}

/// An entry of `GET /repos/{owner}/{repo}/pulls/{number}/files`.
#[derive(Deserialize)]
pub(super) struct RestFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u32,
    deletions: u32,
    /// Missing for binary files and diffs too large for the API.
    patch: Option<String>,
}

pub(super) fn detail_from(
    data: DetailData,
    now_millis: i64,
) -> Result<PullRequestDetail, ForgeError> {
    let repository = data.repository.ok_or(ForgeError::NotFound)?;
    let merge_methods = [
        (repository.merge_commit_allowed, MergeMethod::Merge),
        (repository.squash_merge_allowed, MergeMethod::Squash),
        (repository.rebase_merge_allowed, MergeMethod::Rebase),
    ]
    .into_iter()
    .filter_map(|(allowed, method)| allowed.then_some(method))
    .collect();
    let pull_request = repository.pull_request.ok_or(ForgeError::NotFound)?;
    let mut reviewers: Vec<Reviewer> = pull_request
        .latest_reviews
        .nodes
        .into_iter()
        .filter_map(|review| {
            Some(Reviewer {
                name: review.author?.login,
                state: review_state(&review.state),
            })
        })
        .collect();
    for request in pull_request.review_requests.nodes {
        let Some(reviewer) = request.requested_reviewer else {
            continue;
        };
        let Some(name) = reviewer.login.or(reviewer.name) else {
            continue;
        };
        if !reviewers.iter().any(|existing| existing.name == name) {
            reviewers.push(Reviewer {
                name,
                state: ReviewState::Requested,
            });
        }
    }
    let checks = pull_request
        .commits
        .nodes
        .into_iter()
        .last()
        .map(|node| checks_of(node.commit, now_millis))
        .unwrap_or_default();
    let mut pending_comments = Vec::new();
    let review_threads: Vec<ReviewThread> = pull_request
        .review_threads
        .nodes
        .into_iter()
        .filter_map(|thread| thread_from(thread, &mut pending_comments))
        .collect();
    for review in pull_request.pending_reviews.nodes {
        for draft in review.comments.nodes {
            if !pending_comments.iter().any(|known| known.id == draft.id) {
                pending_comments.push(pending_from(draft, &review_threads));
            }
        }
    }
    let mergeability = match pull_request.mergeable.as_str() {
        "MERGEABLE" => Mergeability::Mergeable,
        "CONFLICTING" => Mergeability::Conflicting,
        _ => Mergeability::Unknown,
    };
    Ok(PullRequestDetail {
        supports: PullRequestSupport::github(),
        forge_id: pull_request.id,
        repository: repository.name_with_owner,
        mergeability,
        merge_methods,
        can_edit: pull_request.viewer_can_update,
        body: pull_request.body,
        changed_files: pull_request.changed_files,
        reviewers,
        voters: Vec::new(),
        labels: pull_request
            .labels
            .nodes
            .into_iter()
            .map(|label| PullRequestLabel {
                name: label.name,
                color: label.color,
            })
            .collect(),
        checks,
        review_threads,
        tasks: Vec::new(),
        pending_comments,
        merge_blockers: Vec::new(),
        timeline: pull_request
            .timeline_items
            .nodes
            .into_iter()
            .filter_map(timeline_item_from)
            .collect(),
    })
}

pub(super) fn file_from(file: RestFile) -> PullRequestFile {
    let status = match file.status.as_str() {
        "added" | "copied" => DiffFileStatus::Added,
        "removed" => DiffFileStatus::Deleted,
        "renamed" => DiffFileStatus::Renamed,
        _ => DiffFileStatus::Modified,
    };
    let binary = file.patch.is_none() && file.additions == 0 && file.deletions == 0;
    PullRequestFile {
        file: DiffFile {
            path: file.filename,
            old_path: file.previous_filename,
            status,
            additions: (!binary).then_some(file.additions),
            deletions: (!binary).then_some(file.deletions),
        },
        patch: file.patch,
    }
}

fn review_state(state: &str) -> ReviewState {
    match state {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "DISMISSED" => ReviewState::Dismissed,
        _ => ReviewState::Commented,
    }
}

/// The checks of `commit`, with the runs that have more to come when nothing else says the
/// commit is still being checked.
fn checks_of(commit: Commit, now_millis: i64) -> Vec<PullRequestCheck> {
    let mut checks: Vec<_> = commit
        .status_check_rollup
        .into_iter()
        .flat_map(|rollup| rollup.contexts.nodes)
        .filter_map(check_from)
        .collect();
    if !checks
        .iter()
        .any(|check| check.state == ChecksState::Pending)
    {
        checks.extend(
            runs::unfinished(commit.check_suites.as_ref(), now_millis).map(|suite| {
                PullRequestCheck {
                    name: suite.name().to_owned(),
                    state: ChecksState::Pending,
                    skipped: false,
                    url: suite.url().map(str::to_owned),
                }
            }),
        );
    }
    checks
}

fn check_from(context: CheckContext) -> Option<PullRequestCheck> {
    let skipped = context.conclusion.as_deref() == Some("SKIPPED");
    let (name, state, url) = if context.typename == "CheckRun" {
        let state = if context.status.as_deref() != Some("COMPLETED") {
            ChecksState::Pending
        } else {
            match context.conclusion.as_deref() {
                Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => ChecksState::Passing,
                _ => ChecksState::Failing,
            }
        };
        (context.name?, state, context.details_url)
    } else {
        let state = match context.state.as_deref() {
            Some("SUCCESS") => ChecksState::Passing,
            Some("PENDING" | "EXPECTED") => ChecksState::Pending,
            _ => ChecksState::Failing,
        };
        (context.context?, state, context.target_url)
    };
    Some(PullRequestCheck {
        name,
        state,
        skipped,
        url,
    })
}

/// The thread as everyone sees it, with the viewer's pending comments moved to `pending`;
/// `None` when it has no others.
fn thread_from(mut thread: ThreadNode, pending: &mut Vec<PendingComment>) -> Option<ReviewThread> {
    if let Some(last) = thread.latest.and_then(|mut page| page.nodes.pop())
        && thread
            .comments
            .nodes
            .last()
            .is_none_or(|comment| comment.id != last.id)
    {
        thread.comments.nodes.push(last);
    }
    let side = match thread.diff_side.as_deref() {
        Some("LEFT") => DiffSide::Old,
        _ => DiffSide::New,
    };
    let (drafts, published): (Vec<CommentNode>, Vec<CommentNode>) = thread
        .comments
        .nodes
        .into_iter()
        .partition(|comment| comment.state.as_deref() == Some("PENDING"));
    let is_new = published.is_empty() && !drafts.is_empty();
    pending.extend(drafts.into_iter().map(|comment| PendingComment {
        id: comment.id,
        thread_id: (!is_new).then(|| thread.id.clone()),
        path: Some(thread.path.clone()),
        line: thread.line,
        side,
        body: comment.body,
    }));
    if is_new {
        return None;
    }
    Some(ReviewThread {
        id: thread.id,
        path: Some(thread.path),
        line: thread.line,
        side,
        resolved: thread.is_resolved,
        comments: published
            .into_iter()
            .map(|comment| ReviewComment {
                id: comment.id,
                author: comment.author.map(|author| author.login),
                body: comment.body,
                created_at: comment.created_at,
                url: comment.url,
                source: String::new(),
                mentions: Vec::new(),
            })
            .collect(),
    })
}

/// A pending comment that no thread's page had, in the thread it answers.
fn pending_from(draft: Draft, threads: &[ReviewThread]) -> PendingComment {
    let thread = draft.reply_to.and_then(|answered| {
        threads
            .iter()
            .find(|thread| thread.comments.iter().any(|each| each.id == answered.id))
    });
    PendingComment {
        id: draft.id,
        thread_id: thread.map(|thread| thread.id.clone()),
        path: draft.path,
        line: thread.map_or(draft.line, |thread| thread.line),
        side: thread.map(|thread| thread.side).unwrap_or_default(),
        body: draft.body,
    }
}

fn timeline_item_from(node: TimelineNode) -> Option<TimelineItem> {
    let author = node.author.map(|author| author.login);
    match node.typename.as_str() {
        "IssueComment" => Some(TimelineItem::Comment {
            id: String::new(),
            author,
            body: node.body.unwrap_or_default(),
            created_at: node.created_at?,
            url: node.url.unwrap_or_default(),
            mentions: Vec::new(),
        }),
        "PullRequestReview" => Some(TimelineItem::Review {
            author,
            state: review_state(node.state.as_deref().unwrap_or_default()),
            body: node.body.unwrap_or_default(),
            created_at: node.submitted_at?,
            url: node.url.unwrap_or_default(),
        }),
        "PullRequestCommit" => {
            let commit = node.commit?;
            let author = commit
                .author
                .and_then(|actor| actor.user.map(|user| user.login).or(actor.name));
            Some(TimelineItem::Commit {
                sha: commit.abbreviated_oid,
                message: commit.message_headline,
                author,
                created_at: commit.committed_date,
                url: node.url.unwrap_or_default(),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::parse_graphql;

    #[test]
    fn review_thread_includes_the_latest_comment_once_across_the_page_boundary() {
        let comment = |id: usize| {
            serde_json::json!({
                "id": id.to_string(), "author": {"login": if id > 50 { "reviewer" } else { "owner" }},
                "body": "Feedback", "createdAt": "2026-11-07T10:00:00Z", "url": "https://example.com"
            })
        };
        for last in [50, 51] {
            let node = serde_json::json!({
                "id":"t", "isResolved":false, "path":"file.rs", "line":1,
                "comments":{"nodes":(1..=50).map(comment).collect::<Vec<_>>()},
                "latest":{"nodes":[comment(last)]}
            });
            let thread = thread_from(serde_json::from_value(node).unwrap(), &mut Vec::new());
            let thread = thread.unwrap();
            assert_eq!(thread.comments.len(), last);
            assert_eq!(thread.comments.last().unwrap().id, last.to_string());
        }
    }

    const RESPONSE: &str = r###"{"data":{"repository":{"nameWithOwner":"nxtvoid/avzx",
        "mergeCommitAllowed":false,"squashMergeAllowed":true,"rebaseMergeAllowed":true,
        "pullRequest":{"id":"PR_kw1","mergeable":"CONFLICTING","viewerCanUpdate":true,
        "body":"## summary\nupdates deps","changedFiles":21,
        "reviewRequests":{"nodes":[
            {"requestedReviewer":{"__typename":"User","login":"ana"}},
            {"requestedReviewer":{"__typename":"Team","name":"core"}},
            {"requestedReviewer":{"__typename":"User","login":"luis"}}
        ]},
        "latestReviews":{"nodes":[{"author":{"login":"luis"},"state":"APPROVED"}]},
        "labels":{"nodes":[{"name":"deps","color":"0366d6"}]},
        "timelineItems":{"nodes":[
            {"__typename":"PullRequestCommit","url":"https://c/1","commit":{"abbreviatedOid":"abc1234","messageHeadline":"chore: bump","committedDate":"2026-11-07T10:00:00Z","author":{"name":"Me","user":{"login":"nxtvoid"}}}},
            {"__typename":"IssueComment","author":{"login":"ana"},"body":"looks good","createdAt":"2026-11-07T11:00:00Z","url":"https://c/2"},
            {"__typename":"PullRequestReview","author":{"login":"luis"},"state":"APPROVED","body":"","submittedAt":"2026-11-07T12:00:00Z","url":"https://c/3"}
        ]},
        "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{"nodes":[
            {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://ci/1"},
            {"__typename":"CheckRun","name":"lint","status":"IN_PROGRESS","conclusion":null,"detailsUrl":null},
            {"__typename":"CheckRun","name":"docs","status":"COMPLETED","conclusion":"SKIPPED","detailsUrl":null},
            {"__typename":"StatusContext","context":"deploy","state":"SUCCESS","targetUrl":"https://deploy"}
        ]}}}}]},
        "reviewThreads":{"nodes":[
            {"id":"PRRT_1","isResolved":false,"path":"src/a.rs","line":12,"comments":{"nodes":[
                {"author":{"login":"ana"},"body":"Rename this","createdAt":"2026-11-07T10:00:00Z","url":"https://c/4"}
            ]}}
        ]}
    }}}}"###;

    #[test]
    fn pending_replies_a_long_threads_page_leaves_out_are_kept() {
        let mut core = parse_graphql::<DetailData>(RESPONSE).unwrap();
        let mut thread = core
            .repository
            .as_mut()
            .and_then(|repository| repository.pull_request.as_mut())
            .map(|pull_request| std::mem::take(&mut pull_request.review_threads))
            .unwrap();
        thread.nodes[0].comments.nodes[0].id = "c1".into();
        let activity = ActivityData {
            repository: Some(ActivityRepository {
                pull_request: Some(ActivityPullRequest {
                    timeline_items: Nodes::default(),
                    reviews: serde_json::from_value(serde_json::json!({ "nodes": [
                        { "comments": { "nodes": [
                            { "id": "d1", "body": "First", "path": "src/a.rs", "line": null,
                                "replyTo": { "id": "c1" } },
                            { "id": "d2", "body": "New", "path": "src/b.rs", "line": 3,
                                "replyTo": null }
                        ] } }
                    ] }))
                    .unwrap(),
                    review_threads: thread,
                }),
            }),
        };
        let detail = detail_from(with_activity(core, activity), 0).unwrap();
        let pending: Vec<_> = detail
            .pending_comments
            .iter()
            .map(|each| (each.id.as_str(), each.thread_id.as_deref(), each.line))
            .collect();
        assert_eq!(
            pending,
            [("d1", Some("PRRT_1"), Some(12)), ("d2", None, Some(3))]
        );
    }

    #[test]
    fn the_viewers_pending_comments_stay_out_of_the_threads() {
        let comment = |id: &str, state: &str| {
            serde_json::json!({ "id": id, "state": state, "author": { "login": "ana" },
                "body": id, "createdAt": "2026-11-07T10:00:00Z", "url": "https://example.com" })
        };
        let node = |comments: Vec<serde_json::Value>| {
            let latest = comments.last().cloned();
            serde_json::from_value::<ThreadNode>(serde_json::json!({
                "id": "t", "isResolved": false, "path": "a.rs", "line": 4, "diffSide": "LEFT",
                "comments": { "nodes": comments }, "latest": { "nodes": [latest] }
            }))
            .unwrap()
        };
        let mut pending = Vec::new();

        let answered = vec![comment("c1", "SUBMITTED"), comment("c2", "PENDING")];
        let thread = thread_from(node(answered), &mut pending).unwrap();
        assert_eq!(thread.comments.len(), 1);
        assert_eq!(thread.side, DiffSide::Old);
        assert_eq!(pending[0].thread_id.as_deref(), Some("t"));

        let started = vec![comment("c3", "PENDING")];
        assert_eq!(thread_from(node(started), &mut pending), None);
        assert_eq!((pending.len(), pending[1].id.as_str()), (2, "c3"));
        assert_eq!(pending[1].thread_id, None);
    }

    #[test]
    fn the_two_halves_make_the_same_detail_as_one_response() {
        let core = r#"{"data":{"repository":{"nameWithOwner":"o/r",
            "mergeCommitAllowed":true,"squashMergeAllowed":true,"rebaseMergeAllowed":true,
            "pullRequest":{"id":"PR_1","mergeable":"MERGEABLE","viewerCanUpdate":false,
            "body":"","changedFiles":1,"reviewRequests":{"nodes":[]},
            "latestReviews":{"nodes":[]},"labels":{"nodes":[]},"commits":{"nodes":[]}}}}}"#;
        let activity = r#"{"data":{"repository":{"pullRequest":{
            "timelineItems":{"nodes":[{"__typename":"IssueComment","author":{"login":"ana"},
                "body":"hi","createdAt":"2026-11-07T11:00:00Z","url":"https://c/2"}]},
            "reviewThreads":{"nodes":[{"id":"PRRT_1","isResolved":true,"path":"a.rs",
                "line":null,"comments":{"nodes":[]}}]}}}}}"#;

        let detail = parse_graphql::<DetailData>(core)
            .and_then(|core| {
                let activity = parse_graphql::<ActivityData>(activity)?;
                detail_from(with_activity(core, activity), 0)
            })
            .unwrap();

        assert_eq!(detail.timeline.len(), 1);
        assert_eq!(detail.review_threads[0].id, "PRRT_1");
        assert_eq!(detail.merge_methods.len(), 3);
    }

    #[test]
    fn reads_people_labels_checks_threads_and_timeline() {
        let detail = parse_graphql::<DetailData>(RESPONSE)
            .and_then(|data| detail_from(data, 0))
            .unwrap();

        assert_eq!(detail.repository, "nxtvoid/avzx");
        assert_eq!(detail.forge_id, "PR_kw1");
        assert_eq!(detail.mergeability, Mergeability::Conflicting);
        assert_eq!(
            detail.merge_methods,
            [MergeMethod::Squash, MergeMethod::Rebase]
        );
        assert!(detail.can_edit);
        assert_eq!(detail.review_threads[0].id, "PRRT_1");
        assert_eq!(detail.changed_files, 21);
        let reviewers: Vec<_> = detail
            .reviewers
            .iter()
            .map(|reviewer| (reviewer.name.as_str(), reviewer.state))
            .collect();
        assert_eq!(
            reviewers,
            [
                ("luis", ReviewState::Approved),
                ("ana", ReviewState::Requested),
                ("core", ReviewState::Requested),
            ]
        );
        assert_eq!(detail.labels[0].color, "0366d6");
        let checks: Vec<_> = detail
            .checks
            .iter()
            .map(|check| (check.name.as_str(), check.state))
            .collect();
        assert_eq!(
            checks,
            [
                ("build", ChecksState::Failing),
                ("lint", ChecksState::Pending),
                ("docs", ChecksState::Passing),
                ("deploy", ChecksState::Passing),
            ]
        );
        assert!(detail.checks[2].skipped && !detail.checks[3].skipped);
        assert_eq!(detail.review_threads[0].comments[0].body, "Rename this");
        assert!(matches!(
            &detail.timeline[..],
            [
                TimelineItem::Commit { sha, author: Some(author), .. },
                TimelineItem::Comment { .. },
                TimelineItem::Review { state: ReviewState::Approved, .. },
            ] if sha == "abc1234" && author == "nxtvoid"
        ));
    }

    #[test]
    fn reads_rest_files_and_spots_binaries() {
        let files: Vec<RestFile> = serde_json::from_str(
            r#"[
                {"filename":"src/a.rs","status":"modified","additions":2,"deletions":1,"patch":"@@ -1 +1,2 @@\n-a\n+b\n+c"},
                {"filename":"new.rs","previous_filename":"old.rs","status":"renamed","additions":0,"deletions":0,"patch":""},
                {"filename":"logo.png","status":"added","additions":0,"deletions":0}
            ]"#,
        )
        .unwrap();

        let files: Vec<_> = files.into_iter().map(file_from).collect();

        assert_eq!(files[0].file.status, DiffFileStatus::Modified);
        assert_eq!(files[0].file.additions, Some(2));
        assert_eq!(files[1].file.old_path.as_deref(), Some("old.rs"));
        assert_eq!(files[1].file.status, DiffFileStatus::Renamed);
        assert_eq!(files[2].file.additions, None);
        assert!(files[2].patch.is_none());
    }
}
