//! Bitbucket Cloud's JSON, and how it maps onto hoshi-core's pull request types.

use hoshi_core::{
    ChecksState, DiffFile, DiffFileStatus, DiffSide, ForgeKind, MergeBlocker, MergeMethod,
    PendingComment, PullRequest, PullRequestCheck, PullRequestState, PullRequestTask, ReviewAction,
    ReviewApproval, ReviewAsk, ReviewComment, ReviewState, ReviewThread, ReviewTurn, Reviewer,
    ReviewerCandidate, TimelineItem,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Deserialize)]
pub struct Page<T> {
    #[serde(default = "Vec::new")]
    pub values: Vec<T>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub uuid: Option<String>,
    pub account_id: Option<String>,
    pub nickname: Option<String>,
    pub display_name: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

impl User {
    /// App accounts have no nickname, only a display name.
    pub fn login(&self) -> Option<String> {
        self.nickname.clone().or_else(|| self.display_name.clone())
    }

    /// Whether both are the same account; nicknames are not unique.
    fn is(&self, other: &Self) -> bool {
        match (&self.uuid, &other.uuid) {
            (Some(uuid), Some(other)) => uuid == other,
            _ => self.login() == other.login(),
        }
    }

    /// The account as someone to ask for a review; `None` without what a request needs.
    pub fn candidate(&self) -> Option<ReviewerCandidate> {
        Some(ReviewerCandidate {
            id: self.uuid.clone()?,
            login: self.login()?,
            name: self.display_name.clone(),
            shares_login: false,
        })
    }

    /// A person's login; `None` for an app account.
    fn person(&self) -> Option<String> {
        if self.kind.as_deref() == Some("app_user") {
            return None;
        }
        self.login()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Link {
    pub href: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Links {
    pub html: Option<Link>,
}

impl Links {
    fn html(&self) -> Option<String> {
        self.html.as_ref().map(|link| link.href.clone())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Branch {
    pub name: String,
    /// Only on a pull request's destination, and only when asked for with `fields`.
    #[serde(default)]
    pub merge_strategies: Vec<String>,
    pub default_merge_strategy: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitRef {
    pub hash: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepositoryName {
    pub full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Endpoint {
    pub branch: Branch,
    pub commit: Option<CommitRef>,
    /// `None` once a fork is deleted.
    pub repository: Option<RepositoryName>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Participant {
    pub user: Option<User>,
    pub role: Option<String>,
    #[serde(default)]
    pub approved: bool,
    pub state: Option<String>,
    pub participated_on: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawPullRequest {
    pub id: u32,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// The description again, with Bitbucket's rendering.
    pub summary: Option<Content>,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    pub author: Option<User>,
    pub source: Endpoint,
    pub destination: Endpoint,
    pub updated_on: String,
    #[serde(default)]
    pub links: Links,
    #[serde(default)]
    pub reviewers: Vec<User>,
    #[serde(default)]
    pub participants: Vec<Participant>,
    pub task_count: Option<u32>,
}

/// A pull request's reviewers, read to send them back with a change.
#[derive(Debug, Deserialize)]
pub struct CurrentReviewers {
    pub author: Option<User>,
    pub reviewers: Option<Vec<User>>,
}

impl CurrentReviewers {
    /// `None` when Bitbucket left any out: a list sent back without them would remove them.
    pub fn uuids(&self) -> Option<Vec<String>> {
        self.reviewers
            .as_ref()?
            .iter()
            .map(|user| user.uuid.clone())
            .collect()
    }
}

impl RawPullRequest {
    pub fn state(&self) -> PullRequestState {
        match self.state.trim().to_ascii_uppercase().as_str() {
            "MERGED" => PullRequestState::Merged,
            "DECLINED" | "SUPERSEDED" => PullRequestState::Closed,
            _ if self.draft => PullRequestState::Draft,
            _ => PullRequestState::Open,
        }
    }

    pub fn head_commit(&self) -> Option<&str> {
        self.source
            .commit
            .as_ref()
            .map(|commit| commit.hash.as_str())
    }

    /// Whether its branch lives in `full_name` rather than in a fork.
    pub fn comes_from(&self, full_name: &str) -> bool {
        self.source
            .repository
            .as_ref()
            .is_some_and(|repository| repository.full_name.eq_ignore_ascii_case(full_name))
    }

    pub fn url(&self) -> String {
        self.links.html().unwrap_or_default()
    }

    /// The description as markdown hoshi can show.
    pub fn body(&self) -> String {
        match &self.summary {
            Some(summary) if summary.raw == self.description => summary.readable(),
            _ => self.description.clone(),
        }
    }
}

/// What a listing leaves out and other endpoints add: checks, open threads, tasks, votes,
/// conflicts, line counts and who spoke when.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub checks: Option<ChecksState>,
    pub unresolved_comments: u32,
    pub changes_requested: bool,
    pub changes_requested_by: Vec<String>,
    pub conflicts: bool,
    pub additions: u32,
    pub deletions: u32,
    pub comment_actions: Vec<ReviewAction>,
    pub vote_actions: Vec<ReviewAction>,
    pub approvals: Vec<ReviewApproval>,
}

pub fn pull_request(raw: &RawPullRequest, summary: Summary) -> PullRequest {
    let author = raw.author.as_ref().and_then(User::login);
    let actions: Vec<ReviewAction> = summary
        .comment_actions
        .iter()
        .chain(&summary.vote_actions)
        .cloned()
        .collect();
    let turn = ReviewTurn::of(
        author.as_deref(),
        &actions,
        &summary.changes_requested_by,
        &summary.approvals,
    );
    PullRequest {
        forge: ForgeKind::Bitbucket,
        number: raw.id,
        title: raw.title.clone(),
        url: raw.url(),
        author,
        head_branch: raw.source.branch.name.clone(),
        head_sha: raw.head_commit().map(str::to_owned),
        base_branch: raw.destination.branch.name.clone(),
        state: raw.state(),
        checks: summary.checks,
        unresolved_comments: summary.unresolved_comments,
        open_tasks: raw.task_count.unwrap_or_default(),
        changes_requested: summary.changes_requested,
        turn,
        conflicts: summary.conflicts,
        additions: summary.additions,
        deletions: summary.deletions,
        updated_at: raw.updated_on.clone(),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawStatus {
    pub key: Option<String>,
    pub name: Option<String>,
    pub state: String,
    pub url: Option<String>,
}

fn status_state(state: &str) -> ChecksState {
    match state {
        "SUCCESSFUL" => ChecksState::Passing,
        "INPROGRESS" => ChecksState::Pending,
        _ => ChecksState::Failing,
    }
}

/// One check per key; a rerun reuses its key and the later report wins.
pub fn checks(statuses: &[RawStatus]) -> Vec<PullRequestCheck> {
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, PullRequestCheck> = HashMap::new();
    for status in statuses {
        let name = status
            .name
            .clone()
            .or_else(|| status.key.clone())
            .unwrap_or_default();
        let key = status.key.clone().unwrap_or_else(|| name.clone());
        if !latest.contains_key(&key) {
            order.push(key.clone());
        }
        latest.insert(
            key,
            PullRequestCheck {
                name,
                state: status_state(&status.state),
                skipped: false,
                url: status.url.clone(),
            },
        );
    }
    order
        .into_iter()
        .filter_map(|key| latest.remove(&key))
        .collect()
}

pub fn checks_state(checks: &[PullRequestCheck]) -> Option<ChecksState> {
    if checks.is_empty() {
        return None;
    }
    let any = |state| checks.iter().any(|check| check.state == state);
    Some(if any(ChecksState::Failing) {
        ChecksState::Failing
    } else if any(ChecksState::Pending) {
        ChecksState::Pending
    } else {
        ChecksState::Passing
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct Content {
    #[serde(default)]
    pub raw: String,
    /// Bitbucket's rendering, the only place a mention's name appears.
    pub html: Option<String>,
}

impl Content {
    /// The markdown with mentions named and Bitbucket's attribute lists left out.
    pub fn readable(&self) -> String {
        strip_attribute_lists(&self.named().0)
    }

    /// The markdown as Bitbucket keeps it with mentions named, and the names.
    fn named(&self) -> (String, Vec<String>) {
        name_mentions(&self.raw, self.html.as_deref().unwrap_or_default())
    }
}

/// `@{account_id}` as `@Display Name`, for the accounts the rendering names, and the names.
fn name_mentions(raw: &str, html: &str) -> (String, Vec<String>) {
    const MARK: &str = "data-atlassian-id=\"";
    let mut names = HashMap::new();
    let mut rest = html;
    while let Some(start) = rest.find(MARK) {
        rest = &rest[start + MARK.len()..];
        let Some(end) = rest.find('"') else { break };
        let id = &rest[..end];
        let Some(text) = rest[end..]
            .split_once('>')
            .and_then(|(_, after)| after.split_once('<'))
            .map(|(text, _)| text)
        else {
            break;
        };
        if let Some(name) = text.strip_prefix('@').filter(|name| !name.is_empty()) {
            names.insert(format!("@{{{id}}}"), format!("@{}", unescape_html(name)));
        }
    }
    let mut text = raw.to_owned();
    let mut named = Vec::new();
    for (mention, name) in names {
        if text.contains(&mention) {
            text = text.replace(&mention, &name);
            named.push(name[1..].to_owned());
        }
    }
    named.sort();
    (text, named)
}

fn unescape_html(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

/// `@Display Name` or `@nickname` of one of `users` as the `@{account_id}` Bitbucket
/// notifies; code spans and blocks stay as written.
pub fn encode_mentions(text: &str, users: &[User]) -> String {
    let mut names: Vec<(String, &str)> = Vec::new();
    let mut known = HashSet::new();
    for user in users {
        let Some(id) = user.account_id.as_deref() else {
            continue;
        };
        for name in [&user.display_name, &user.nickname].into_iter().flatten() {
            let name = name.trim().to_lowercase();
            if !name.is_empty() && known.insert(name.clone()) {
                names.push((name, id));
            }
        }
    }
    if names.is_empty() || !text.contains('@') {
        return text.to_owned();
    }
    names.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-' || c == '.';
    let mut out = String::with_capacity(text.len());
    let mut code: Option<usize> = None;
    let mut previous: Option<char> = None;
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let c = rest.chars().next().unwrap_or_default();
        if c == '`' {
            let ticks = rest.chars().take_while(|tick| *tick == '`').count();
            out.push_str(&rest[..ticks]);
            index += ticks;
            code = match code {
                None => Some(ticks),
                Some(open) if ticks == open || (open >= 3 && ticks > open) => None,
                open => open,
            };
            previous = Some('`');
            continue;
        }
        if c == '@' && code.is_none() && !previous.is_some_and(word) {
            let after = &rest[1..];
            let found = names.iter().find(|(name, _)| {
                after
                    .get(..name.len())
                    .is_some_and(|head| head.to_lowercase() == *name)
                    && !after[name.len()..]
                        .chars()
                        .next()
                        .is_some_and(|next| next.is_alphanumeric() || next == '_')
            });
            if let Some((name, id)) = found {
                out.push_str(&format!("@{{{id}}}"));
                index += 1 + name.len();
                previous = Some('}');
                continue;
            }
        }
        out.push(c);
        index += c.len_utf8();
        previous = Some(c);
    }
    out
}

/// Drops the `{: data-layout='center' }` Bitbucket writes after images.
fn strip_attribute_lists(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("){: ") {
        let after = &rest[start + 1..];
        match after.find('}').filter(|end| !after[..*end].contains('\n')) {
            Some(end) => {
                out.push_str(&rest[..=start]);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[..start + 4]);
                rest = &rest[start + 4..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, Deserialize)]
pub struct Inline {
    pub path: String,
    pub from: Option<u32>,
    pub to: Option<u32>,
    pub start_from: Option<u32>,
    pub start_to: Option<u32>,
}

impl Inline {
    /// The new file's line when it has one, else the old one's.
    fn line(&self) -> Option<u32> {
        self.to.or(self.from)
    }

    fn side(&self) -> DiffSide {
        match (self.to, self.from) {
            (None, Some(_)) => DiffSide::Old,
            _ => DiffSide::New,
        }
    }

    /// What posts another comment at the same place.
    pub fn to_json(&self) -> Value {
        let mut place = json!({ "path": self.path });
        for (key, line) in [
            ("from", self.from),
            ("to", self.to),
            ("start_from", self.start_from),
            ("start_to", self.start_to),
        ] {
            if let Some(line) = line {
                place[key] = json!(line);
            }
        }
        place
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Parent {
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawComment {
    pub id: u64,
    pub content: Content,
    pub user: Option<User>,
    pub created_on: String,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub pending: bool,
    pub inline: Option<Inline>,
    pub parent: Option<Parent>,
    pub resolution: Option<serde_json::Value>,
    #[serde(default)]
    pub links: Links,
}

impl RawComment {
    fn shown(&self) -> bool {
        !self.deleted && !self.pending && !self.content.raw.trim().is_empty()
    }

    fn by_app(&self) -> bool {
        self.user
            .as_ref()
            .is_some_and(|user| user.kind.as_deref() == Some("app_user"))
    }

    fn review_comment(&self, fallback_url: &str) -> ReviewComment {
        let (source, mentions) = self.content.named();
        let body = strip_attribute_lists(&source);
        ReviewComment {
            id: self.id.to_string(),
            author: self.user.as_ref().and_then(User::login),
            source: if source == body {
                String::new()
            } else {
                source
            },
            body,
            created_at: self.created_on.clone(),
            url: self.links.html().unwrap_or_else(|| fallback_url.to_owned()),
            mentions,
        }
    }
}

/// The first comment of each reply chain, found through the parents of every comment,
/// shown or not.
fn roots(comments: &[RawComment]) -> HashMap<u64, u64> {
    let parent: HashMap<u64, Option<u64>> = comments
        .iter()
        .map(|comment| (comment.id, comment.parent.as_ref().map(|parent| parent.id)))
        .collect();
    comments
        .iter()
        .map(|comment| {
            let mut root = comment.id;
            for _ in 0..comments.len() {
                match parent.get(&root).copied().flatten() {
                    Some(up) if parent.contains_key(&up) => root = up,
                    _ => break,
                }
            }
            (comment.id, root)
        })
        .collect()
}

/// Comments people left on a line of code or on the whole pull request, one thread per
/// reply chain, oldest first. Bitbucket lets either kind be resolved. An app's word on the
/// whole pull request is a report, not a review.
pub fn review_threads(comments: &[RawComment], pull_request_url: &str) -> Vec<ReviewThread> {
    let roots = roots(comments);
    let by_id: HashMap<u64, &RawComment> = comments.iter().map(|each| (each.id, each)).collect();
    let mut order: Vec<u64> = Vec::new();
    let mut threads: HashMap<u64, Vec<&RawComment>> = HashMap::new();
    for comment in comments {
        let root = roots[&comment.id];
        let general = by_id[&root].inline.is_none();
        if !comment.shown() || (general && comment.by_app()) {
            continue;
        }
        threads
            .entry(root)
            .or_insert_with(|| {
                order.push(root);
                Vec::new()
            })
            .push(comment);
    }
    order
        .into_iter()
        .map(|root| {
            let head = by_id[&root];
            let inline = head.inline.as_ref();
            let mut chain = threads.remove(&root).unwrap_or_default();
            chain.sort_by(|a, b| a.created_on.cmp(&b.created_on));
            ReviewThread {
                id: root.to_string(),
                path: inline.map(|inline| inline.path.clone()),
                line: inline.and_then(Inline::line),
                side: inline.map(Inline::side).unwrap_or_default(),
                resolved: head
                    .resolution
                    .as_ref()
                    .is_some_and(|value| !value.is_null()),
                comments: chain
                    .iter()
                    .map(|comment| comment.review_comment(pull_request_url))
                    .collect(),
            }
        })
        .collect()
}

/// The comments of the account's unfinished review, in the order written; Bitbucket shows
/// nobody else's.
pub fn pending(comments: &[RawComment]) -> Vec<&RawComment> {
    let mut pending: Vec<&RawComment> = comments
        .iter()
        .filter(|comment| comment.pending && !comment.deleted)
        .collect();
    pending.sort_by_key(|comment| comment.id);
    pending
}

/// The comment everyone sees that `pending` was already published as, answering `parent`: the
/// same words by the same account at the same place, written later.
pub fn published_copy(
    pending: &RawComment,
    parent: Option<u64>,
    comments: &[RawComment],
) -> Option<u64> {
    let author = |comment: &RawComment| comment.user.as_ref()?.uuid.clone();
    let place = |comment: &RawComment| comment.inline.as_ref().map(Inline::to_json);
    let writer = author(pending)?;
    comments
        .iter()
        .find(|each| {
            each.shown()
                && author(each).as_ref() == Some(&writer)
                && each.created_on > pending.created_on
                && each.content.raw == pending.content.raw
                && each.parent.as_ref().map(|parent| parent.id) == parent
                && (parent.is_some() || place(each) == place(pending))
        })
        .map(|each| each.id)
}

pub fn pending_comments(comments: &[RawComment]) -> Vec<PendingComment> {
    let roots = roots(comments);
    let by_id: HashMap<u64, &RawComment> = comments.iter().map(|each| (each.id, each)).collect();
    pending(comments)
        .into_iter()
        .map(|comment| {
            let root = roots[&comment.id];
            let inline = by_id[&root].inline.as_ref();
            PendingComment {
                id: comment.id.to_string(),
                thread_id: (root != comment.id).then(|| root.to_string()),
                path: inline.map(|inline| inline.path.clone()),
                line: inline.and_then(Inline::line),
                side: inline.map(Inline::side).unwrap_or_default(),
                body: comment.content.named().0,
            }
        })
        .collect()
}

fn is_login(login: Option<&str>, other: Option<&str>) -> bool {
    matches!((login, other), (Some(login), Some(other)) if login.eq_ignore_ascii_case(other))
}

/// Open threads whose last word isn't `author`'s.
pub fn unresolved_threads(comments: &[RawComment], author: Option<&str>) -> u32 {
    let threads = review_threads(comments, "");
    threads
        .iter()
        .filter(|thread| !thread.resolved)
        .filter(|thread| {
            let last = thread
                .comments
                .last()
                .and_then(|last| last.author.as_deref());
            !is_login(last, author)
        })
        .count() as u32
}

/// Every comment and reply people left, as what passes the turn.
pub fn comment_actions(comments: &[RawComment]) -> Vec<ReviewAction> {
    comments
        .iter()
        .filter(|comment| !comment.deleted && !comment.pending)
        .filter_map(|comment| {
            Some(ReviewAction {
                by: comment.user.as_ref()?.person()?,
                ask: ReviewAsk::Comment,
                at: comment.created_on.clone(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitAuthor {
    pub raw: Option<String>,
    pub user: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawCommit {
    pub hash: String,
    #[serde(default)]
    pub message: String,
    pub date: String,
    pub author: Option<CommitAuthor>,
    #[serde(default)]
    pub links: Links,
}

/// `Name <email>` without the address.
fn author_name(raw: &str) -> String {
    raw.split('<').next().unwrap_or(raw).trim().to_owned()
}

/// Comments outside code, votes and commits, oldest first.
pub fn timeline(
    pull_request: &RawPullRequest,
    comments: &[RawComment],
    commits: &[RawCommit],
) -> Vec<TimelineItem> {
    let url = pull_request.url();
    let roots = roots(comments);
    let by_id: HashMap<u64, &RawComment> = comments.iter().map(|each| (each.id, each)).collect();
    let mut items: Vec<TimelineItem> = comments
        .iter()
        .filter(|comment| comment.shown())
        .filter(|comment| {
            by_id
                .get(&roots[&comment.id])
                .is_none_or(|root| root.inline.is_none())
        })
        .map(|comment| {
            let review = comment.review_comment(&url);
            TimelineItem::Comment {
                id: review.id,
                author: review.author,
                body: review.body,
                created_at: review.created_at,
                url: review.url,
                mentions: review.mentions,
            }
        })
        .collect();
    items.extend(pull_request.participants.iter().filter_map(|participant| {
        let state = vote(participant)?;
        Some(TimelineItem::Review {
            author: participant.user.as_ref().and_then(User::login),
            state,
            body: String::new(),
            created_at: participant.participated_on.clone()?,
            url: url.clone(),
        })
    }));
    items.extend(commits.iter().map(|commit| {
        let author = commit.author.as_ref().and_then(|author| {
            author
                .user
                .as_ref()
                .and_then(User::login)
                .or_else(|| author.raw.as_deref().map(author_name))
        });
        TimelineItem::Commit {
            sha: commit.hash.chars().take(7).collect(),
            message: commit.message.lines().next().unwrap_or_default().to_owned(),
            author,
            created_at: commit.date.clone(),
            url: commit.links.html().unwrap_or_else(|| url.clone()),
        }
    }));
    items.sort_by(|a, b| created_at(a).cmp(created_at(b)));
    items
}

fn created_at(item: &TimelineItem) -> &str {
    match item {
        TimelineItem::Comment { created_at, .. }
        | TimelineItem::Review { created_at, .. }
        | TimelineItem::Commit { created_at, .. } => created_at,
    }
}

/// Whether a participant asked for changes; a listing leaves participants out.
pub fn changes_requested(pull_request: &RawPullRequest) -> bool {
    asking_for_changes(pull_request).next().is_some()
}

fn asking_for_changes(pull_request: &RawPullRequest) -> impl Iterator<Item = &Participant> {
    pull_request
        .participants
        .iter()
        .filter(|participant| vote(participant) == Some(ReviewState::ChangesRequested))
}

pub fn changes_requested_by(pull_request: &RawPullRequest) -> Vec<String> {
    asking_for_changes(pull_request)
        .filter_map(|participant| participant.user.as_ref()?.login())
        .collect()
}

/// An entry of a pull request's activity log, newest first; only requests for changes matter.
#[derive(Debug, Clone, Deserialize)]
pub struct RawActivity {
    pub changes_requested: Option<RawVote>,
    pub approval: Option<RawVote>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawVote {
    pub date: String,
    pub user: Option<User>,
}

/// Standing requests for changes, dated by the activity log. `participated_on` follows the
/// reviewer's comments, so it only stands in when the log doesn't reach back to the vote.
pub fn vote_actions(pull_request: &RawPullRequest, activity: &[RawActivity]) -> Vec<ReviewAction> {
    asking_for_changes(pull_request)
        .filter_map(|participant| {
            let user = participant.user.as_ref()?;
            Some(ReviewAction {
                by: user.person()?,
                ask: ReviewAsk::ChangesRequested,
                at: voted_at(participant, activity, |entry| {
                    entry.changes_requested.as_ref()
                })?,
            })
        })
        .collect()
}

/// Standing approvals, dated like requests for changes.
pub fn approvals(pull_request: &RawPullRequest, activity: &[RawActivity]) -> Vec<ReviewApproval> {
    pull_request
        .participants
        .iter()
        .filter(|participant| vote(participant) == Some(ReviewState::Approved))
        .filter_map(|participant| {
            Some(ReviewApproval {
                by: participant.user.as_ref()?.person()?,
                at: voted_at(participant, activity, |entry| entry.approval.as_ref())?,
            })
        })
        .collect()
}

/// Whether anyone voted, which is when the activity log is worth reading.
pub fn has_votes(pull_request: &RawPullRequest) -> bool {
    pull_request
        .participants
        .iter()
        .any(|participant| vote(participant).is_some())
}

fn voted_at(
    participant: &Participant,
    activity: &[RawActivity],
    kind: impl Fn(&RawActivity) -> Option<&RawVote>,
) -> Option<String> {
    let user = participant.user.as_ref()?;
    let same = |other: &User| match (&other.uuid, &user.uuid) {
        (Some(a), Some(b)) => a == b,
        _ => other.login().is_some() && other.login() == user.login(),
    };
    activity
        .iter()
        .filter_map(kind)
        .find(|vote| vote.user.as_ref().is_some_and(same))
        .map(|vote| vote.date.clone())
        .or_else(|| participant.participated_on.clone())
}

fn vote(participant: &Participant) -> Option<ReviewState> {
    if participant.approved {
        return Some(ReviewState::Approved);
    }
    match participant.state.as_deref() {
        Some("approved") => Some(ReviewState::Approved),
        Some("changes_requested") => Some(ReviewState::ChangesRequested),
        _ => None,
    }
}

/// Requested reviewers with their vote; who else voted is in [`voters`].
pub fn reviewers(pull_request: &RawPullRequest) -> Vec<Reviewer> {
    pull_request
        .reviewers
        .iter()
        .filter_map(|reviewer| {
            let state = pull_request
                .participants
                .iter()
                .filter(|each| each.user.as_ref().is_some_and(|user| user.is(reviewer)))
                .find_map(vote)
                .unwrap_or(ReviewState::Requested);
            Some(Reviewer {
                name: reviewer.login()?,
                state,
            })
        })
        .collect()
}

/// Who voted without being a reviewer, as Bitbucket lists them apart.
pub fn voters(pull_request: &RawPullRequest) -> Vec<Reviewer> {
    pull_request
        .participants
        .iter()
        .filter_map(|participant| {
            let user = participant.user.as_ref()?;
            let name = user.login()?;
            let state = vote(participant)?;
            let asked = pull_request
                .reviewers
                .iter()
                .any(|reviewer| reviewer.is(user));
            (participant.role.as_deref() != Some("REVIEWER") && !asked)
                .then_some(Reviewer { name, state })
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiffPath {
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawDiffStat {
    pub status: String,
    pub lines_added: Option<u32>,
    pub lines_removed: Option<u32>,
    pub old: Option<DiffPath>,
    pub new: Option<DiffPath>,
}

pub fn diff_files(stats: &[RawDiffStat]) -> Vec<DiffFile> {
    stats
        .iter()
        .filter_map(|stat| {
            let old = stat.old.as_ref().map(|old| old.path.clone());
            let path = stat
                .new
                .as_ref()
                .map(|new| new.path.clone())
                .or_else(|| old.clone())?;
            let status = match stat.status.as_str() {
                "added" => DiffFileStatus::Added,
                "removed" => DiffFileStatus::Deleted,
                "renamed" => DiffFileStatus::Renamed,
                _ => DiffFileStatus::Modified,
            };
            Some(DiffFile {
                old_path: (status == DiffFileStatus::Renamed).then_some(old).flatten(),
                path,
                status,
                additions: stat.lines_added,
                deletions: stat.lines_removed,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommentRef {
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawTask {
    pub id: u64,
    pub content: Content,
    pub state: String,
    pub creator: Option<User>,
    pub comment: Option<CommentRef>,
    pub created_on: String,
    #[serde(default)]
    pub pending: bool,
}

/// The tasks people can see, oldest first; pending ones belong to an unpublished review.
pub fn tasks(raw: &[RawTask]) -> Vec<PullRequestTask> {
    let mut tasks: Vec<PullRequestTask> = raw
        .iter()
        .filter(|task| !task.pending)
        .map(|task| PullRequestTask {
            id: task.id.to_string(),
            body: task.content.readable().trim().to_owned(),
            resolved: task.state.eq_ignore_ascii_case("RESOLVED"),
            author: task.creator.as_ref().and_then(User::login),
            comment_id: task.comment.as_ref().map(|comment| comment.id.to_string()),
            created_at: task.created_on.clone(),
        })
        .collect();
    tasks.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    tasks
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckDefinition {
    pub kind: Option<String>,
}

/// One entry of `mergeability/checks`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawMergeCheck {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_as_false")]
    pub blocking: bool,
    pub reason: Option<String>,
    pub state: Option<String>,
    pub check: Option<CheckDefinition>,
    pub requirement: Option<serde_json::Value>,
    pub observed: Option<serde_json::Value>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "null_as_false")]
    pub queued: bool,
}

fn null_as_false<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or_default())
}

/// The number in a check's `requirement` or `observed`: the field whose name has `hint`,
/// else the first one, as the field names vary by kind.
fn number(value: Option<&serde_json::Value>, hint: &str) -> Option<u32> {
    fn as_u32(value: &serde_json::Value) -> Option<u32> {
        value.as_u64().and_then(|number| u32::try_from(number).ok())
    }
    match value? {
        serde_json::Value::Object(fields) => fields
            .iter()
            .filter(|(name, _)| !hint.is_empty() && name.contains(hint))
            .find_map(|(_, field)| as_u32(field))
            .or_else(|| fields.values().find_map(as_u32)),
        value => as_u32(value),
    }
}

/// Whether Git finds conflicts, when the checks say.
pub fn git_conflicts(checks: &[RawMergeCheck]) -> Option<bool> {
    checks
        .iter()
        .find(|check| check.kind == "git_mergeability_check")
        .and_then(|check| match check.reason.as_deref()? {
            "clean" => Some(false),
            "conflicts" | "merge_impossible" => Some(true),
            _ => None,
        })
}

/// What holds the merge back, from the checks that block it now. A state other than open
/// is left out: the panel tells draft, merged and declined apart already.
pub fn merge_blockers(checks: &[RawMergeCheck]) -> Vec<MergeBlocker> {
    let mut blockers = Vec::new();
    for check in checks.iter().filter(|check| check.blocking) {
        let blocker = match check.kind.as_str() {
            "pullrequest_state_check" if check.state.as_deref() == Some("OPEN") => {
                MergeBlocker::Queued
            }
            "pullrequest_state_check" => continue,
            "current_user_permission_check" => MergeBlocker::Permission,
            "git_mergeability_check" => MergeBlocker::Conflicts,
            "merge_queue_check" if check.queued => MergeBlocker::Queued,
            "standard_merge_check" => standard_blocker(check),
            _ => MergeBlocker::Other {
                name: check.name.clone(),
            },
        };
        if !blockers.contains(&blocker) {
            blockers.push(blocker);
        }
    }
    blockers
}

fn standard_blocker(check: &RawMergeCheck) -> MergeBlocker {
    let kind = check
        .check
        .as_ref()
        .and_then(|check| check.kind.as_deref())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let hint = if kind.contains("approv") {
        "approv"
    } else if kind.contains("build") {
        "success"
    } else {
        ""
    };
    let required = number(check.requirement.as_ref(), hint);
    let current = number(check.observed.as_ref(), hint);
    if kind.contains("approv") {
        MergeBlocker::Approvals {
            required,
            current,
            default_reviewers: kind.contains("default"),
        }
    } else if kind.contains("build") {
        MergeBlocker::Builds { required, current }
    } else if kind.contains("task") {
        MergeBlocker::OpenTasks
    } else if kind.contains("change") {
        MergeBlocker::ChangesRequested
    } else if kind.contains("behind") {
        MergeBlocker::Behind {
            maximum: required,
            current,
        }
    } else {
        MergeBlocker::Other { name: None }
    }
}

/// Bitbucket's strategies behind each of hoshi's merge methods, most wanted first.
const STRATEGIES: [(MergeMethod, &[&str]); 4] = [
    (MergeMethod::Merge, &["merge_commit"]),
    (MergeMethod::Squash, &["squash", "squash_fast_forward"]),
    (
        MergeMethod::Rebase,
        &["rebase_fast_forward", "rebase_merge"],
    ),
    (MergeMethod::FastForward, &["fast_forward"]),
];

/// The methods the destination branch allows with the strategy each one merges with, the
/// branch's default first. A branch read without its strategies allows the usual three.
pub fn merge_methods(branch: &Branch) -> Vec<(MergeMethod, &'static str)> {
    let listed = |strategy: &str| {
        branch
            .merge_strategies
            .iter()
            .any(|allowed| allowed == strategy)
    };
    let default = branch
        .default_merge_strategy
        .as_deref()
        .filter(|default| branch.merge_strategies.is_empty() || listed(default));
    let allowed = |strategy: &str| {
        (branch.merge_strategies.is_empty() && strategy != "fast_forward") || listed(strategy)
    };
    let mut methods: Vec<(MergeMethod, &'static str)> = STRATEGIES
        .iter()
        .filter_map(|(method, strategies)| {
            let chosen = strategies
                .iter()
                .find(|strategy| Some(**strategy) == default)
                .or_else(|| strategies.iter().find(|strategy| allowed(strategy)))?;
            Some((*method, *chosen))
        })
        .collect();
    methods.sort_by_key(|(_, strategy)| Some(*strategy) != default);
    methods
}

/// The strategy `method` merges into `branch` with; one the branch doesn't allow when none
/// is, so Bitbucket refuses in its own words.
pub fn merge_strategy(branch: &Branch, method: MergeMethod) -> &'static str {
    merge_methods(branch)
        .into_iter()
        .find(|(allowed, _)| *allowed == method)
        .map(|(_, strategy)| strategy)
        .or_else(|| {
            STRATEGIES
                .iter()
                .find(|(each, _)| *each == method)
                .and_then(|(_, strategies)| strategies.first().copied())
        })
        .unwrap_or("merge_commit")
}

#[cfg(test)]
mod tests;
