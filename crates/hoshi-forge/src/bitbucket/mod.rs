//! Bitbucket Cloud (bitbucket.org) through its REST API, signed in with an Atlassian API
//! token. Listings carry no checks, open threads or line counts, so those come from their
//! own endpoints and are kept per pull request until it changes.

mod actions;
mod model;
mod patch;
mod pipelines;
mod scopes;

use crate::{
    CheckLogs, Forge, ForgeError, NewPullRequest, PullRequestConversation, PullRequestFile,
    RepositoryRef,
};
use actions::Plan;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hoshi_core::{
    ChecksState, ForgeKind, MergeMethod, Mergeability, PullRequest, PullRequestAction,
    PullRequestCheck, PullRequestDetail, PullRequestLabel, PullRequestSupport, RemoteRepository,
    ReviewVerdict, ReviewerCandidate,
};
use model::{
    CurrentReviewers, Page, RawActivity, RawComment, RawCommit, RawDiffStat, RawMergeCheck,
    RawPullRequest, RawStatus, RawTask, Summary, User,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::config::RedirectAuthHeaders;

pub use scopes::{PIPELINE_SCOPES, REQUIRED_SCOPES, create_token_url};

const API_URL: &str = "https://api.bitbucket.org/2.0";
/// Bitbucket answers an empty page, without an error, to anything larger.
const PAGE_LEN: u32 = 50;
const MAX_PAGES: usize = 10;
/// Comments come oldest first, so a cut would lose the newest, pending ones among them.
const MAX_COMMENT_PAGES: usize = 40;
/// A cut would make a name two people share look like one person's.
const MAX_MEMBER_PAGES: usize = 100;
const SEARCH_LIMIT: u32 = 20;
/// Without `Retry-After`, a rate limit is waited out this long.
const DEFAULT_RETRY_SECS: u64 = 60;
/// Running checks are read again this often; finished ones only when the head moves.
const PENDING_CHECKS_FRESH_FOR: Duration = Duration::from_secs(30);
const CHECKS_FRESH_FOR: Duration = Duration::from_secs(2 * 60);
/// Comments bump `updated_on`; this only covers a missed bump.
const COMMENTS_FRESH_FOR: Duration = Duration::from_secs(10 * 60);
/// Votes may not bump `updated_on`, and a moving base branch never does.
const REVIEW_FRESH_FOR: Duration = Duration::from_secs(5 * 60);
/// How long a workspace's members are kept while someone types a name.
const MEMBERS_FRESH_FOR: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A merge Bitbucket hasn't finished when it answers is asked about this often, for this long.
const MERGE_POLL_EVERY: Duration = Duration::from_secs(1);
const MERGE_FOLLOWED_FOR: Duration = Duration::from_secs(15);
/// Diffs past this size come without patches, like GitHub's.
const MAX_DIFF_BYTES: u64 = 8 * 1024 * 1024;
const ALL_STATES: &str = "state=OPEN&state=MERGED&state=DECLINED&state=SUPERSEDED";
/// A pull request with the merge strategies its destination branch allows, which Bitbucket
/// only sends when asked.
const WITH_STRATEGIES: &str =
    "fields=%2Bdestination.branch.merge_strategies,%2Bdestination.branch.default_merge_strategy";

/// An Atlassian account's email and one of its API tokens.
#[derive(Clone, PartialEq, Eq)]
pub struct BitbucketCredentials {
    pub email: String,
    pub token: String,
}

impl std::fmt::Debug for BitbucketCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BitbucketCredentials")
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

impl BitbucketCredentials {
    /// One line each, as the credential store keeps them.
    pub fn encode(&self) -> String {
        format!("{}\n{}", self.email, self.token)
    }

    pub fn decode(text: &str) -> Option<Self> {
        let (email, token) = text.split_once('\n')?;
        let credentials = Self {
            email: email.trim().to_owned(),
            token: token.trim().to_owned(),
        };
        credentials.is_usable().then_some(credentials)
    }

    /// A value a header can't carry would fail the request with the secret in the error.
    fn is_usable(&self) -> bool {
        let safe = |value: &str| {
            !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        };
        safe(&self.email) && safe(&self.token)
    }

    fn header(&self) -> String {
        let pair = format!("{}:{}", self.email, self.token);
        format!("Basic {}", BASE64.encode(pair))
    }
}

type CredentialSource = Box<dyn Fn() -> Option<BitbucketCredentials> + Send + Sync>;

/// The account a token signs in as, and the scopes hoshi needs that it lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitbucketAccess {
    pub login: String,
    /// In [`REQUIRED_SCOPES`]'s form. When Bitbucket doesn't list the token's scopes, only
    /// the read scopes can be checked, by reading; `write:pullrequest` is then assumed.
    pub missing_scopes: Vec<String>,
}

/// What Bitbucket answered, before it is read as a result.
struct Reply {
    status: u16,
    text: String,
    retry_after: Option<u64>,
    /// `x-oauth-scopes`: what the token may do.
    granted: Option<String>,
    /// `x-accepted-oauth-scopes`: what the endpoint asks for.
    accepted: Option<String>,
    location: Option<String>,
}

impl Reply {
    fn into_result(self) -> Result<String, ForgeError> {
        let message = || rejection_message(&self.text, self.status);
        match self.status {
            200..=299 => Ok(self.text),
            401 => Err(ForgeError::Unauthorized),
            403 => Err(ForgeError::Forbidden {
                message: message(),
                scopes: scopes::lacking(
                    &self.text,
                    self.accepted.as_deref(),
                    self.granted.as_deref(),
                ),
            }),
            404 => Err(ForgeError::NotFound),
            409 => Err(ForgeError::Conflict(message())),
            429 => Err(ForgeError::RateLimited {
                retry_after_secs: self.retry_after.unwrap_or(DEFAULT_RETRY_SECS),
            }),
            400..=499 => Err(ForgeError::Rejected(message())),
            status => Err(ForgeError::Unexpected(format!("HTTP {status}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// What was last read beside a pull request, and the state it belongs to.
#[derive(Debug, Clone)]
struct Extras {
    updated_on: String,
    commit: Option<String>,
    summary: Summary,
    checks_read_at: Instant,
    comments_read_at: Instant,
    /// `None` until both reads succeed, so a failed one is tried again.
    review_read_at: Option<Instant>,
    /// When to count the lines again after a read of them failed; `None` once counted.
    recount_at: Option<Instant>,
}

type PullRequestKey = (String, String, u32);

/// What a branch's pull request is looked up against: the name Bitbucket gives the
/// repository and its main branch.
#[derive(Debug, Clone)]
struct Home {
    full_name: String,
    main_branch: Option<String>,
}

/// A workspace's accounts, and when they were read. Locked while they are read, so whoever
/// asks meanwhile waits for the same list.
type Members = Arc<Mutex<Option<(Instant, Vec<User>)>>>;

pub struct Bitbucket {
    pub(crate) api: String,
    agent: ureq::Agent,
    source: CredentialSource,
    credentials: Mutex<Option<BitbucketCredentials>>,
    homes: Mutex<HashMap<(String, String), Home>>,
    extras: Mutex<HashMap<PullRequestKey, Extras>>,
    members: Mutex<HashMap<String, Members>>,
    /// What the reviews that failed halfway had published, for the next try, by the email of
    /// the account that sent them.
    unfinished: Mutex<HashMap<(String, PullRequestKey), SentReview>>,
    /// One per pull request, held from reading its reviewers to sending the new list, so
    /// changes made at once don't undo each other.
    changing_reviewers: Mutex<HashMap<PullRequestKey, Arc<Mutex<()>>>>,
}

/// How far a review got.
#[derive(Default)]
struct SentReview {
    /// The comment each pending one was published as, and what it said then.
    comments: HashMap<u64, (u64, String)>,
    tasks: HashSet<u64>,
    /// The comment with the review's own words, and what it says.
    words: Option<(u64, String)>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

type Answer = ureq::http::Response<ureq::Body>;

fn read_reply(mut answer: Answer) -> Result<Reply, ForgeError> {
    let header = |name: &str| {
        answer
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let retry_after = header("retry-after").and_then(|value| value.trim().parse().ok());
    let granted = header("x-oauth-scopes");
    let accepted = header("x-accepted-oauth-scopes");
    let location = header("location");
    let status = answer.status().as_u16();
    let text = answer
        .body_mut()
        .with_config()
        .limit(MAX_DIFF_BYTES)
        .read_to_string()
        .map_err(|error| ForgeError::Network(error.to_string()))?;
    Ok(Reply {
        status,
        text,
        retry_after,
        granted,
        accepted,
        location,
    })
}

impl Bitbucket {
    pub fn new(source: impl Fn() -> Option<BitbucketCredentials> + Send + Sync + 'static) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .max_idle_age(Duration::from_secs(90))
            // Diffs redirect within the API; private repositories need the header there too.
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .build()
            .into();
        Self {
            api: API_URL.to_owned(),
            agent,
            source: Box::new(source),
            credentials: Mutex::new(None),
            homes: Mutex::new(HashMap::new()),
            extras: Mutex::new(HashMap::new()),
            members: Mutex::new(HashMap::new()),
            unfinished: Mutex::new(HashMap::new()),
            changing_reviewers: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_credentials(credentials: BitbucketCredentials) -> Self {
        Self::new(move || Some(credentials.clone()))
    }

    fn credentials(&self) -> Result<BitbucketCredentials, ForgeError> {
        let mut credentials = lock(&self.credentials);
        if credentials.is_none() {
            *credentials = (self.source)().filter(BitbucketCredentials::is_usable);
        }
        credentials.clone().ok_or(ForgeError::Unauthorized)
    }

    /// `path` is under the API root, or a `next` link Bitbucket sent, which must stay on it.
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<String, ForgeError> {
        let reply = self.send(method, path, body)?;
        if reply.status == 401 {
            self.forget_credentials();
        }
        reply.into_result()
    }

    fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply, ForgeError> {
        read_reply(self.call(method, path, body)?)
    }

    fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Answer, ForgeError> {
        self.call_within(REQUEST_TIMEOUT, method, path, body)
    }

    fn call_within(
        &self,
        timeout: Duration,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Answer, ForgeError> {
        let timeout = Some(timeout);
        let url = if path.starts_with('/') {
            format!("{}{path}", self.api)
        } else if path.starts_with(&format!("{}/", self.api)) {
            path.to_owned()
        } else {
            return Err(ForgeError::Unexpected(
                "a link off the Bitbucket API".into(),
            ));
        };
        let credentials = self.credentials()?;
        let authorization = credentials.header();
        let payload = body.map(Value::to_string);
        let sent = match method {
            Method::Get => self
                .agent
                .get(&url)
                .config()
                .timeout_global(timeout)
                .build()
                .header("Authorization", &authorization)
                .call(),
            Method::Delete => self
                .agent
                .delete(&url)
                .config()
                .timeout_global(timeout)
                .build()
                .header("Authorization", &authorization)
                .call(),
            // Bitbucket refuses JSON that is empty, so a request without a body says nothing
            // of its type.
            Method::Post | Method::Put => {
                let request = match method {
                    Method::Post => self.agent.post(&url),
                    _ => self.agent.put(&url),
                }
                .config()
                .timeout_global(timeout)
                .build()
                .header("Authorization", &authorization);
                match &payload {
                    Some(payload) => request
                        .header("Content-Type", "application/json")
                        .send(payload.as_str()),
                    None => request.send_empty(),
                }
            }
        };
        sent.map_err(|error| ForgeError::Network(error.to_string()))
    }

    /// The account the token signs in as, and which of [`REQUIRED_SCOPES`] it lacks. Only
    /// reads: the token's scopes come from the header Bitbucket answers with, or, without
    /// it, from one read per read scope.
    pub fn check_access(&self) -> Result<BitbucketAccess, ForgeError> {
        let reply = self.send(Method::Get, "/user", None)?;
        if reply.status == 401 {
            self.forget_credentials();
        }
        let granted = reply.granted.as_deref().and_then(scopes::from_header);
        let user: User = serde_json::from_str(&reply.into_result()?)
            .map_err(|error| ForgeError::Unexpected(error.to_string()))?;
        let login = user
            .login()
            .ok_or_else(|| ForgeError::Unexpected("the account has no name".into()))?;
        let missing_scopes = match granted {
            Some(granted) => scopes::missing(&granted, &REQUIRED_SCOPES),
            None => self.probe_read_scopes(&user)?,
        };
        Ok(BitbucketAccess {
            login,
            missing_scopes,
        })
    }

    /// The read scopes whose read was refused.
    fn probe_read_scopes(&self, user: &User) -> Result<Vec<String>, ForgeError> {
        let mut probes = vec![
            (
                "read:workspace:bitbucket",
                "/user/workspaces?pagelen=1".to_owned(),
            ),
            (
                "read:repository:bitbucket",
                "/repositories?role=member&pagelen=1".to_owned(),
            ),
        ];
        if let Some(uuid) = &user.uuid {
            probes.push((
                "read:pullrequest:bitbucket",
                format!("/pullrequests/{}?pagelen=1", encode(uuid)),
            ));
        }
        let mut missing = Vec::new();
        for (scope, path) in probes {
            match self.request(Method::Get, &path, None) {
                Ok(_) => {}
                Err(ForgeError::Forbidden { .. }) => missing.push(scope.to_owned()),
                Err(error @ (ForgeError::Unauthorized | ForgeError::RateLimited { .. })) => {
                    return Err(error);
                }
                Err(error) => eprintln!("hoshi: couldn't check a Bitbucket scope: {error}"),
            }
        }
        Ok(missing)
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ForgeError> {
        let text = self.request(Method::Get, path, None)?;
        serde_json::from_str(&text).map_err(|error| ForgeError::Unexpected(error.to_string()))
    }

    /// Every page of a listing, up to [`MAX_PAGES`].
    fn get_all<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, ForgeError> {
        self.get_pages(path, MAX_PAGES)
    }

    fn get_pages<T: DeserializeOwned>(
        &self,
        path: &str,
        pages: usize,
    ) -> Result<Vec<T>, ForgeError> {
        let mut values = Vec::new();
        let mut next = Some(path.to_owned());
        for _ in 0..pages {
            let Some(url) = next.take() else { break };
            let page: Page<T> = self.get(&url)?;
            values.extend(page.values);
            next = page.next;
        }
        Ok(values)
    }

    fn home(&self, repository: &RepositoryRef) -> Result<Home, ForgeError> {
        let key = (repository.owner.clone(), repository.name.clone());
        if let Some(home) = lock(&self.homes).get(&key) {
            return Ok(home.clone());
        }
        #[derive(Deserialize)]
        struct Repository {
            full_name: String,
            mainbranch: Option<model::Branch>,
        }
        let found: Repository = self.get(&format!(
            "{}?fields=full_name,mainbranch.name",
            repository_path(repository)
        ))?;
        let home = Home {
            full_name: found.full_name,
            main_branch: found.mainbranch.map(|branch| branch.name),
        };
        lock(&self.homes).insert(key, home.clone());
        Ok(home)
    }

    fn statuses(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<RawStatus>, ForgeError> {
        self.get_all(&format!(
            "{}/statuses?pagelen={PAGE_LEN}",
            pull_request_path(repository, number)
        ))
    }

    fn comments(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<RawComment>, ForgeError> {
        let path = pull_request_path(repository, number);
        self.get_pages(
            &format!("{path}/comments?pagelen={PAGE_LEN}"),
            MAX_COMMENT_PAGES,
        )
    }

    fn tasks(&self, repository: &RepositoryRef, number: u32) -> Result<Vec<RawTask>, ForgeError> {
        self.get_all(&format!(
            "{}/tasks?pagelen={PAGE_LEN}",
            pull_request_path(repository, number)
        ))
    }

    fn merge_checks(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<RawMergeCheck>, ForgeError> {
        self.get_all(&format!(
            "{}/mergeability/checks",
            pull_request_path(repository, number)
        ))
    }

    /// Merges with the strategy behind `method` that the destination branch allows.
    fn merge(
        &self,
        repository: &RepositoryRef,
        number: u32,
        method: MergeMethod,
    ) -> Result<(), ForgeError> {
        let path = pull_request_path(repository, number);
        let raw: RawPullRequest = self.get(&format!("{path}?{WITH_STRATEGIES}"))?;
        let strategy = model::merge_strategy(&raw.destination.branch, method);
        let reply = self.send(
            Method::Post,
            &format!("{path}/merge"),
            Some(&json!({ "merge_strategy": strategy })),
        )?;
        if reply.status == 401 {
            self.forget_credentials();
        }
        let unfinished = (reply.status == 202)
            .then(|| reply.location.clone())
            .flatten();
        reply.into_result()?;
        match unfinished {
            Some(task) => self.follow_merge(&task),
            None => Ok(()),
        }
    }

    /// Waits a while for a merge Bitbucket took but hadn't finished, to tell why it failed.
    /// One in a merge queue, still running after that, or whose state can't be read, is left
    /// to show in the pull request.
    fn follow_merge(&self, task: &str) -> Result<(), ForgeError> {
        let until = Instant::now() + MERGE_FOLLOWED_FOR;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            let reply = self
                .call_within(left, Method::Get, task, None)
                .and_then(read_reply);
            match reply.map(merge_progress) {
                Ok(MergeProgress::Failed(error)) => return Err(error),
                Ok(MergeProgress::Left) => return Ok(()),
                Ok(MergeProgress::Running) | Err(ForgeError::Network(_)) => {}
                Err(error) => {
                    eprintln!("hoshi: following a Bitbucket merge failed: {error}");
                    return Ok(());
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            std::thread::sleep(MERGE_POLL_EVERY.min(left));
        }
    }

    fn diffstat(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<RawDiffStat>, ForgeError> {
        self.get_all(&format!(
            "{}/diffstat?pagelen={PAGE_LEN}",
            pull_request_path(repository, number)
        ))
    }

    /// The pull request with its checks, open threads and line counts, reading only what
    /// changed since the last time.
    fn summarize(
        &self,
        repository: &RepositoryRef,
        raw: &RawPullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let key = (repository.owner.clone(), repository.name.clone(), raw.id);
        let cached = lock(&self.extras).get(&key).cloned();
        let now = Instant::now();
        let commit = raw.head_commit().map(str::to_owned);
        let same_head = cached
            .as_ref()
            .is_some_and(|extras| extras.commit == commit);
        let same_update = cached
            .as_ref()
            .is_some_and(|extras| extras.updated_on == raw.updated_on);
        let open = !raw.state().is_finished();
        let mut summary = cached
            .as_ref()
            .map(|extras| extras.summary.clone())
            .unwrap_or_default();

        let mut checks_read_at = cached.as_ref().map_or(now, |extras| extras.checks_read_at);
        let checks_age = now.duration_since(checks_read_at);
        let checks_stale = match summary.checks {
            Some(ChecksState::Pending) => checks_age >= PENDING_CHECKS_FRESH_FOR,
            _ => checks_age >= CHECKS_FRESH_FOR,
        };
        if (!same_head || (open && checks_stale))
            && let Some(statuses) = best_effort(self.statuses(repository, raw.id))?
        {
            summary.checks = model::checks_state(&model::checks(&statuses));
            checks_read_at = now;
        }
        let mut recount_at = cached.as_ref().and_then(|extras| extras.recount_at);
        if !same_head || recount_at.is_some_and(|at| now >= at) {
            recount_at = match best_effort(self.diffstat(repository, raw.id))? {
                Some(stats) => {
                    summary.additions = stats.iter().filter_map(|stat| stat.lines_added).sum();
                    summary.deletions = stats.iter().filter_map(|stat| stat.lines_removed).sum();
                    None
                }
                None => Some(now + CHECKS_FRESH_FOR),
            };
        }
        let mut comments_read_at = cached
            .as_ref()
            .map_or(now, |extras| extras.comments_read_at);
        if (!same_update || now.duration_since(comments_read_at) >= COMMENTS_FRESH_FOR)
            && let Some(comments) = best_effort(self.comments(repository, raw.id))?
        {
            let author = raw.author.as_ref().and_then(User::login);
            summary.unresolved_comments = model::unresolved_threads(&comments, author.as_deref());
            summary.comment_actions = model::comment_actions(&comments);
            comments_read_at = now;
        }
        let mut review_read_at = cached.as_ref().and_then(|extras| extras.review_read_at);
        if !open {
            summary.changes_requested = false;
            summary.changes_requested_by.clear();
            summary.vote_actions.clear();
            summary.approvals.clear();
            summary.conflicts = false;
        } else if !same_update
            || !same_head
            || review_read_at.is_none_or(|at| now.duration_since(at) >= REVIEW_FRESH_FOR)
        {
            let path = pull_request_path(repository, raw.id);
            let full = best_effort(self.get::<RawPullRequest>(&path))?;
            let conflicts = best_effort(self.get::<Page<Value>>(&format!("{path}/conflicts")))?;
            let read_both = full.is_some() && conflicts.is_some();
            if let Some(full) = full {
                summary.changes_requested = model::changes_requested(&full);
                summary.changes_requested_by = model::changes_requested_by(&full);
                let activity = if model::has_votes(&full) {
                    best_effort(
                        self.get::<Page<RawActivity>>(&format!("{path}/activity?pagelen=50")),
                    )?
                    .map(|page| page.values)
                    .unwrap_or_default()
                } else {
                    Vec::new()
                };
                summary.vote_actions = model::vote_actions(&full, &activity);
                summary.approvals = model::approvals(&full, &activity);
            }
            summary.conflicts = conflicts_after_read(summary.conflicts, conflicts);
            if read_both {
                review_read_at = Some(now);
            }
        }
        lock(&self.extras).insert(
            key,
            Extras {
                updated_on: raw.updated_on.clone(),
                commit,
                summary: summary.clone(),
                checks_read_at,
                comments_read_at,
                review_read_at,
                recount_at,
            },
        );
        Ok(model::pull_request(raw, summary))
    }

    fn workspace_members(&self, repository: &RepositoryRef) -> Result<Vec<User>, ForgeError> {
        #[derive(Deserialize)]
        struct Membership {
            user: User,
        }
        let workspace = repository.owner.to_lowercase();
        let known = lock(&self.members).entry(workspace).or_default().clone();
        let mut known = lock(&known);
        if let Some((read_at, members)) = &*known
            && read_at.elapsed() < MEMBERS_FRESH_FOR
        {
            return Ok(members.clone());
        }
        let members: Vec<Membership> = self.get_pages(
            &format!(
                "/workspaces/{}/members?pagelen={PAGE_LEN}",
                encode(&repository.owner)
            ),
            MAX_MEMBER_PAGES,
        )?;
        let members: Vec<User> = members.into_iter().map(|member| member.user).collect();
        *known = Some((Instant::now(), members.clone()));
        Ok(members)
    }

    /// Publishes the pending comments, then the review's own words, then the vote. What was
    /// done before a failure is remembered, so another try goes on from there.
    fn submit_review(
        &self,
        repository: &RepositoryRef,
        number: u32,
        verdict: ReviewVerdict,
        body: &str,
    ) -> Result<(), ForgeError> {
        let comments = self.comments(repository, number)?;
        let key = (
            self.credentials()?.email,
            (repository.owner.clone(), repository.name.clone(), number),
        );
        let mut sent = lock(&self.unfinished).remove(&key).unwrap_or_default();
        let done = self.send_review(
            &pull_request_path(repository, number),
            &comments,
            || self.tasks(repository, number),
            &mut sent,
            verdict,
            body,
        );
        if done.is_err() {
            lock(&self.unfinished).insert(key, sent);
        }
        done
    }

    fn send_review(
        &self,
        path: &str,
        comments: &[RawComment],
        tasks: impl FnOnce() -> Result<Vec<RawTask>, ForgeError>,
        sent: &mut SentReview,
        verdict: ReviewVerdict,
        body: &str,
    ) -> Result<(), ForgeError> {
        let pending = model::pending(comments);
        if !pending.is_empty() {
            let tasks = tasks()?;
            let mut published = Ok(());
            let mut finished = Vec::new();
            for comment in &pending {
                published = self.publish(path, comment, comments, &tasks, sent);
                if published.is_err() {
                    break;
                }
                finished.push(comment.id);
            }
            // Replies go before what they answer, which stays while any of them does.
            let mut left: HashSet<u64> = pending
                .iter()
                .map(|each| each.id)
                .filter(|id| !finished.contains(id))
                .collect();
            for id in finished.into_iter().rev() {
                let answered = pending.iter().any(|each| {
                    left.contains(&each.id)
                        && each.parent.as_ref().is_some_and(|parent| parent.id == id)
                });
                let deleted = match answered {
                    true => Ok(()),
                    false => self.delete_comment(path, id),
                };
                if answered || deleted.is_err() {
                    left.insert(id);
                }
                published = published.and(deleted);
            }
            published?;
        }
        let post = |path: &str| self.request(Method::Post, path, None).map(drop);
        if !body.trim().is_empty() {
            self.say(path, body, &mut sent.words)?;
        }
        match verdict {
            ReviewVerdict::Comment => Ok(()),
            ReviewVerdict::Approve => post(&format!("{path}/approve")),
            ReviewVerdict::RequestChanges => post(&format!("{path}/request-changes")),
        }
    }

    /// Publishes a review's own words, or corrects them if a try before did.
    fn say(
        &self,
        path: &str,
        body: &str,
        said: &mut Option<(u64, String)>,
    ) -> Result<(), ForgeError> {
        let words = json!({ "content": { "raw": body } });
        if let Some((id, before)) = said {
            if before == body {
                return Ok(());
            }
            match self.request(Method::Put, &format!("{path}/comments/{id}"), Some(&words)) {
                Err(ForgeError::NotFound) => {}
                answer => {
                    answer?;
                    *before = body.to_owned();
                    return Ok(());
                }
            }
        }
        *said = Some((self.post_comment(path, &words)?, body.to_owned()));
        Ok(())
    }

    fn post_comment(&self, path: &str, comment: &Value) -> Result<u64, ForgeError> {
        #[derive(Deserialize)]
        struct Posted {
            id: u64,
        }
        let answer = self.request(Method::Post, &format!("{path}/comments"), Some(comment))?;
        serde_json::from_str::<Posted>(&answer)
            .map(|posted| posted.id)
            .map_err(|error| ForgeError::Unexpected(error.to_string()))
    }

    /// Posts a pending comment and its tasks again for everyone, but for what `sent` or
    /// Bitbucket itself has from a try before.
    fn publish(
        &self,
        path: &str,
        comment: &RawComment,
        comments: &[RawComment],
        tasks: &[RawTask],
        sent: &mut SentReview,
    ) -> Result<(), ForgeError> {
        let parent = comment.parent.as_ref().map(|parent| {
            let published = sent.comments.get(&parent.id);
            published.map_or(parent.id, |(posted, _)| *posted)
        });
        if !sent.comments.contains_key(&comment.id)
            && let Some(copy) = model::published_copy(comment, parent, comments)
            && !sent.comments.values().any(|(posted, _)| *posted == copy)
        {
            let said = comment.content.raw.clone();
            sent.comments.insert(comment.id, (copy, said));
        }
        let posted = match sent.comments.get_mut(&comment.id) {
            Some((posted, said)) => {
                if *said != comment.content.raw {
                    let now = json!({ "content": { "raw": comment.content.raw } });
                    let path = format!("{path}/comments/{posted}");
                    self.request(Method::Put, &path, Some(&now))?;
                    said.clone_from(&comment.content.raw);
                }
                *posted
            }
            None => {
                let mut again = json!({ "content": { "raw": comment.content.raw } });
                if let Some(parent) = parent {
                    again["parent"] = json!({ "id": parent });
                } else if let Some(inline) = &comment.inline {
                    again["inline"] = inline.to_json();
                }
                let posted = self.post_comment(path, &again)?;
                let said = comment.content.raw.clone();
                sent.comments.insert(comment.id, (posted, said));
                posted
            }
        };
        let on = |task: &RawTask| task.comment.as_ref().map(|on| on.id);
        for task in tasks {
            if !task.pending || on(task) != Some(comment.id) || sent.tasks.contains(&task.id) {
                continue;
            }
            let there = tasks.iter().any(|each| {
                !each.pending && on(each) == Some(posted) && each.content.raw == task.content.raw
            });
            if !there {
                let again = json!({
                    "content": { "raw": task.content.raw },
                    "comment": { "id": posted },
                });
                self.request(Method::Post, &format!("{path}/tasks"), Some(&again))?;
            }
            sent.tasks.insert(task.id);
        }
        Ok(())
    }

    fn discard_review(
        &self,
        repository: &RepositoryRef,
        number: u32,
        discarded: &[String],
    ) -> Result<(), ForgeError> {
        let path = pull_request_path(repository, number);
        let comments = self.comments(repository, number)?;
        for comment in model::pending(&comments).into_iter().rev() {
            if discarded.contains(&comment.id.to_string()) {
                self.delete_comment(&path, comment.id)?;
            }
        }
        Ok(())
    }

    /// Tries twice, as a pending copy left behind would be published again.
    fn delete_comment(&self, pull_request: &str, id: u64) -> Result<(), ForgeError> {
        let path = format!("{pull_request}/comments/{id}");
        let delete = || match self.request(Method::Delete, &path, None) {
            Err(ForgeError::NotFound) => Ok(()),
            answer => answer.map(drop),
        };
        delete().or_else(|_| delete())
    }

    /// Whom Bitbucket's own page asks to review a new pull request, which its API leaves to
    /// the caller; not the account itself, which can't review what it opens.
    fn default_reviewers(&self, repository: &RepositoryRef) -> Result<Vec<Value>, ForgeError> {
        #[derive(Deserialize)]
        struct DefaultReviewer {
            user: User,
        }
        let reviewers: Vec<DefaultReviewer> = self.get_all(&format!(
            "{}/effective-default-reviewers?pagelen={PAGE_LEN}",
            repository_path(repository)
        ))?;
        if reviewers.is_empty() {
            return Ok(Vec::new());
        }
        let own = self.get::<User>("/user")?.uuid;
        Ok(reviewers
            .into_iter()
            .filter_map(|reviewer| reviewer.user.uuid)
            .filter(|uuid| Some(uuid) != own.as_ref())
            .map(|uuid| json!({ "uuid": uuid }))
            .collect())
    }

    /// Who a comment may mention: the pull request's people, then the workspace's members.
    fn mentionable(&self, repository: &RepositoryRef, number: Option<u32>) -> Vec<User> {
        let mut users = Vec::new();
        if let Some(number) = number
            && let Ok(raw) = self.get::<RawPullRequest>(&pull_request_path(repository, number))
        {
            users.extend(raw.author.clone());
            users.extend(raw.reviewers.iter().cloned());
            users.extend(raw.participants.iter().filter_map(|each| each.user.clone()));
        }
        if let Ok(Some(members)) = best_effort(self.workspace_members(repository)) {
            users.extend(members);
        }
        users
    }

    fn mentions_in(&self, repository: &RepositoryRef, number: Option<u32>, text: &str) -> String {
        if !text.contains('@') {
            return text.to_owned();
        }
        model::encode_mentions(text, &self.mentionable(repository, number))
    }

    fn with_mentions(
        &self,
        repository: &RepositoryRef,
        number: Option<u32>,
        action: &PullRequestAction,
    ) -> PullRequestAction {
        let mut action = action.clone();
        match &mut action {
            PullRequestAction::Comment { body }
            | PullRequestAction::ReplyToThread { body, .. }
            | PullRequestAction::CommentOnLine { body, .. }
            | PullRequestAction::DraftReply { body, .. }
            | PullRequestAction::SubmitReview { body, .. }
            | PullRequestAction::EditComment { body, .. }
            | PullRequestAction::CreateTask { body, .. }
            | PullRequestAction::Edit {
                body: Some(body), ..
            } => {
                *body = self.mentions_in(repository, number, body);
            }
            _ => {}
        }
        action
    }

    fn changing_reviewers(&self, repository: &RepositoryRef, number: u32) -> Arc<Mutex<()>> {
        let key = (
            repository.owner.to_lowercase(),
            repository.name.to_lowercase(),
            number,
        );
        lock(&self.changing_reviewers)
            .entry(key)
            .or_default()
            .clone()
    }

    fn change_reviewers(
        &self,
        repository: &RepositoryRef,
        number: u32,
        add: &[String],
        remove: &[String],
    ) -> Result<(), ForgeError> {
        let path = pull_request_path(repository, number);
        let changing = self.changing_reviewers(repository, number);
        let _changing = lock(&changing);
        let current: CurrentReviewers = self.get(&path)?;
        let author = current.author.as_ref().and_then(|user| user.uuid.as_ref());
        if author.is_some_and(|author| add.contains(author)) {
            return Err(ForgeError::AuthorAsReviewer);
        }
        let known = current.uuids().ok_or(ForgeError::UnknownReviewers)?;
        let mut removed = Vec::new();
        for name in remove {
            if known.contains(name) {
                removed.push(name.clone());
                continue;
            }
            let mut named = current
                .reviewers
                .iter()
                .flatten()
                .filter(|user| user.login().as_deref() == Some(name.as_str()))
                .filter_map(|user| user.uuid.clone());
            removed.extend(named.next());
            if named.next().is_some() {
                return Err(ForgeError::SameName(name.clone()));
            }
        }
        let body = actions::reviewer_list(&known, add, &removed);
        self.request(Method::Put, &path, Some(&body)).map(drop)
    }
}

enum MergeProgress {
    Running,
    Failed(ForgeError),
    /// Done, queued, or not told.
    Left,
}

/// What Bitbucket says of a merge it took. A failed one answers with an error, which is not
/// to be taken for a failure to read it.
fn merge_progress(reply: Reply) -> MergeProgress {
    match reply.status {
        200..=299 => {
            let task: Value = serde_json::from_str(&reply.text).unwrap_or_default();
            if !task["error"].is_null() {
                MergeProgress::Failed(ForgeError::Rejected(rejection_message(
                    &reply.text,
                    reply.status,
                )))
            } else if task["task_status"] == "PENDING" && task["queued_pullrequest"].is_null() {
                MergeProgress::Running
            } else {
                MergeProgress::Left
            }
        }
        400 | 403 | 409 | 422 => match reply.into_result() {
            Err(ForgeError::Forbidden { scopes, .. }) if !scopes.is_empty() => MergeProgress::Left,
            Err(error) => MergeProgress::Failed(error),
            Ok(_) => MergeProgress::Left,
        },
        408 | 500..=599 => MergeProgress::Running,
        _ => MergeProgress::Left,
    }
}

/// A read beside the main one: a refusal leaves the old value, but a rate limit or a lost
/// sign-in stops the whole read.
fn best_effort<T>(result: Result<T, ForgeError>) -> Result<Option<T>, ForgeError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error @ (ForgeError::RateLimited { .. } | ForgeError::Unauthorized)) => Err(error),
        Err(error) => {
            eprintln!("hoshi: a Bitbucket read beside a pull request failed: {error}");
            Ok(None)
        }
    }
}

/// Bitbucket explains a refusal in `error.message`, sometimes with `error.detail`.
fn rejection_message(text: &str, status: u16) -> String {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str);
    let detail = error
        .and_then(|error| error.get("detail"))
        .and_then(Value::as_str);
    match (message, detail) {
        (Some(message), Some(detail)) if !detail.is_empty() => format!("{message}: {detail}"),
        (Some(message), _) => message.to_owned(),
        _ => format!("HTTP {status}"),
    }
}

/// Percent-encodes everything but RFC 3986's unreserved characters.
fn encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// A string inside a `q=` filter.
fn filter_literal(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Pull requests from `branch` of the repository itself; a fork's branch of the same name
/// is another branch.
fn branch_filter(full_name: &str, branch: &str) -> String {
    format!(
        "source.repository.full_name = {} AND source.branch.name = {}",
        filter_literal(full_name),
        filter_literal(branch)
    )
}

fn own_pull_request<'a>(
    values: &'a [RawPullRequest],
    full_name: &str,
) -> Option<&'a RawPullRequest> {
    values.iter().find(|raw| raw.comes_from(full_name))
}

fn repository_path(repository: &RepositoryRef) -> String {
    format!(
        "/repositories/{}/{}",
        encode(&repository.owner),
        encode(&repository.name)
    )
}

fn pull_request_path(repository: &RepositoryRef, number: u32) -> String {
    format!("{}/pullrequests/{number}", repository_path(repository))
}

impl Forge for Bitbucket {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Bitbucket
    }

    fn viewer(&self) -> Result<String, ForgeError> {
        let user: User = self.get("/user")?;
        user.login()
            .ok_or_else(|| ForgeError::Unexpected("the account has no name".into()))
    }

    fn forget_credentials(&self) {
        *lock(&self.credentials) = None;
        lock(&self.homes).clear();
        lock(&self.extras).clear();
        lock(&self.members).clear();
    }

    fn pull_request_for_branch(
        &self,
        repository: &RepositoryRef,
        branch: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        let home = self.home(repository)?;
        if home.main_branch.as_deref() == Some(branch) {
            return Ok(None);
        }
        let page: Page<RawPullRequest> = self.get(&format!(
            "{}/pullrequests?{ALL_STATES}&sort=-updated_on&pagelen=1&q={}",
            repository_path(repository),
            encode(&branch_filter(&home.full_name, branch))
        ))?;
        match own_pull_request(&page.values, &home.full_name) {
            Some(raw) => self.summarize(repository, raw).map(Some),
            None => Ok(None),
        }
    }

    fn pull_request(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<PullRequest, ForgeError> {
        let raw: RawPullRequest = self.get(&pull_request_path(repository, number))?;
        self.summarize(repository, &raw)
    }

    fn create_pull_request(
        &self,
        repository: &RepositoryRef,
        pull_request: &NewPullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let path = format!("{}/pullrequests", repository_path(repository));
        let mut body = json!({
            "title": pull_request.title,
            "description": self.mentions_in(repository, None, &pull_request.body),
            "source": { "branch": { "name": pull_request.head } },
            "destination": { "branch": { "name": pull_request.base } },
            "draft": pull_request.draft,
        });
        let reviewers = best_effort(self.default_reviewers(repository))?.unwrap_or_default();
        if !reviewers.is_empty() {
            body["reviewers"] = json!(reviewers);
        }
        let text = match self.request(Method::Post, &path, Some(&body)) {
            // One of them may have left; the pull request matters more.
            Err(ForgeError::Rejected(reason)) if !reviewers.is_empty() => {
                eprintln!("hoshi: opening a pull request without its default reviewers: {reason}");
                body["reviewers"] = json!([]);
                self.request(Method::Post, &path, Some(&body))?
            }
            answer => answer?,
        };
        let raw: RawPullRequest = serde_json::from_str(&text)
            .map_err(|error| ForgeError::Unexpected(error.to_string()))?;
        self.summarize(repository, &raw)
    }

    fn search_pull_requests(
        &self,
        repository: &RepositoryRef,
        query: &str,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        let query = query.trim().trim_start_matches('#');
        if let Ok(number) = query.parse::<u32>() {
            return match self.pull_request(repository, number) {
                Ok(pull_request) => Ok(vec![pull_request]),
                Err(ForgeError::NotFound) => Ok(Vec::new()),
                Err(error) => Err(error),
            };
        }
        let mut path = format!(
            "{}/pullrequests?{ALL_STATES}&sort=-updated_on&pagelen={SEARCH_LIMIT}",
            repository_path(repository)
        );
        if !query.is_empty() {
            let literal = filter_literal(query);
            let filter = format!("(title ~ {literal} OR source.branch.name ~ {literal})");
            path.push_str(&format!("&q={}", encode(&filter)));
        }
        let page: Page<RawPullRequest> = self.get(&path)?;
        Ok(page
            .values
            .iter()
            .map(|raw| model::pull_request(raw, Summary::default()))
            .collect())
    }

    fn pull_request_detail(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<PullRequestDetail, ForgeError> {
        let path = pull_request_path(repository, number);
        let raw: RawPullRequest = self.get(&format!("{path}?{WITH_STRATEGIES}"))?;
        let statuses = best_effort(self.statuses(repository, number))?.unwrap_or_default();
        let comments = best_effort(self.comments(repository, number))?.unwrap_or_default();
        let tasks = best_effort(self.tasks(repository, number))?.unwrap_or_default();
        let stats = best_effort(self.diffstat(repository, number))?.unwrap_or_default();
        let commits: Vec<RawCommit> =
            best_effort(self.get_all(&format!("{path}/commits?pagelen={PAGE_LEN}")))?
                .unwrap_or_default();
        let open = !raw.state().is_finished();
        let merge_checks = if open {
            best_effort(self.merge_checks(repository, number))?
        } else {
            None
        };
        let mergeability = match merge_checks.as_deref().and_then(model::git_conflicts) {
            Some(true) => Mergeability::Conflicting,
            Some(false) => Mergeability::Mergeable,
            None if !open => Mergeability::Unknown,
            None => mergeability(best_effort(
                self.get::<Page<Value>>(&format!("{path}/conflicts")),
            )?),
        };
        let checks = model::checks(&statuses);
        Ok(PullRequestDetail {
            supports: PullRequestSupport {
                labels: false,
                draft: true,
                reopen: false,
                tasks: true,
                edit_comments: true,
                votes: true,
                comments_beside_review: true,
            },
            forge_id: raw.id.to_string(),
            repository: format!("{}/{}", repository.owner, repository.name),
            mergeability,
            merge_methods: model::merge_methods(&raw.destination.branch)
                .into_iter()
                .map(|(method, _)| method)
                .collect(),
            // Bitbucket doesn't say up front; the forge refuses what the account can't do.
            can_edit: true,
            body: raw.body(),
            changed_files: stats.len() as u32,
            reviewers: model::reviewers(&raw),
            voters: model::voters(&raw),
            labels: Vec::new(),
            review_threads: model::review_threads(&comments, &raw.url()),
            timeline: model::timeline(&raw, &comments, &commits),
            checks,
            tasks: model::tasks(&tasks),
            pending_comments: model::pending_comments(&comments),
            merge_blockers: merge_checks
                .as_deref()
                .map(model::merge_blockers)
                .unwrap_or_default(),
        })
    }

    fn pull_request_conversation(
        &self,
        repository: &RepositoryRef,
        number: u32,
        comments: bool,
    ) -> Result<PullRequestConversation, ForgeError> {
        let (raw, comments) = std::thread::scope(|scope| {
            let comments = comments.then(|| scope.spawn(|| self.comments(repository, number)));
            let raw = self.get::<RawPullRequest>(&pull_request_path(repository, number));
            let comments = comments.map_or(Ok(Vec::new()), |comments| {
                comments.join().unwrap_or_else(|_| {
                    Err(ForgeError::Unexpected("comments read panicked".into()))
                })
            });
            (raw, comments)
        });
        let (raw, comments) = (raw?, comments?);
        let url = raw.url();
        Ok(PullRequestConversation {
            number: raw.id,
            author: raw.author.as_ref().and_then(User::login),
            body: raw.body(),
            review_threads: model::review_threads(&comments, &url),
            url,
        })
    }

    fn pull_request_files(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<PullRequestFile>, ForgeError> {
        let stats = self.diffstat(repository, number)?;
        let patches = match self.request(
            Method::Get,
            &format!("{}/diff", pull_request_path(repository, number)),
            None,
        ) {
            Ok(diff) => patch::split(&diff),
            Err(error @ (ForgeError::RateLimited { .. } | ForgeError::Unauthorized)) => {
                return Err(error);
            }
            Err(_) => HashMap::new(),
        };
        Ok(model::diff_files(&stats)
            .into_iter()
            .map(|file| PullRequestFile {
                patch: patches
                    .get(&file.path)
                    .filter(|hunks| !hunks.is_empty())
                    .cloned(),
                file,
            })
            .collect())
    }

    fn act(
        &self,
        repository: &RepositoryRef,
        number: u32,
        _forge_id: &str,
        action: &PullRequestAction,
    ) -> Result<(), ForgeError> {
        let action = self.with_mentions(repository, Some(number), action);
        let result = match actions::plan(&action) {
            Plan::Request { method, path, body } => self
                .request(
                    method,
                    &format!("{}{path}", pull_request_path(repository, number)),
                    body.as_ref(),
                )
                .map(drop),
            Plan::Merge(method) => self.merge(repository, number, method),
            Plan::Reviewers { add, remove } => {
                self.change_reviewers(repository, number, &add, &remove)
            }
            Plan::SubmitReview { verdict, body } => {
                self.submit_review(repository, number, verdict, &body)
            }
            Plan::DiscardReview { comments } => self.discard_review(repository, number, &comments),
            Plan::Unsupported(reason) => Err(ForgeError::Rejected(reason.to_owned())),
        };
        let key = (repository.owner.clone(), repository.name.clone(), number);
        let ends_review = matches!(
            action,
            PullRequestAction::DiscardReview { .. }
                | PullRequestAction::SetApproved { approved: true }
        );
        // The next review may say the same, and has to say it again.
        if ends_review && result.is_ok() {
            for ((_, on), sent) in lock(&self.unfinished).iter_mut() {
                if *on == key {
                    sent.words = None;
                }
            }
        }
        lock(&self.extras).remove(&key);
        result
    }

    fn reviewer_candidates(
        &self,
        repository: &RepositoryRef,
        query: &str,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError> {
        let needle = query.trim().trim_start_matches('@').to_lowercase();
        let named = |text: &str| text.to_lowercase().contains(&needle);
        let members = self.workspace_members(repository)?;
        let mut candidates: Vec<ReviewerCandidate> = members
            .iter()
            .filter_map(User::candidate)
            .filter(|each| named(&each.login) || each.name.as_deref().is_some_and(named))
            .collect();
        let mut accounts: HashMap<String, HashSet<Option<&String>>> = HashMap::new();
        for member in &members {
            if let Some(login) = member.login() {
                accounts
                    .entry(login)
                    .or_default()
                    .insert(member.uuid.as_ref());
            }
        }
        for candidate in &mut candidates {
            candidate.shares_login = accounts
                .get(&candidate.login)
                .is_some_and(|same| same.len() > 1);
        }
        candidates.sort_by_key(|each| each.login.to_lowercase());
        Ok(candidates)
    }

    fn reviewers(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError> {
        let current: CurrentReviewers = self.get(&pull_request_path(repository, number))?;
        current.uuids().ok_or(ForgeError::UnknownReviewers)?;
        let reviewers = current.reviewers.iter().flatten();
        Ok(reviewers.filter_map(User::candidate).collect())
    }

    fn check_logs(
        &self,
        repository: &RepositoryRef,
        check: &PullRequestCheck,
        lines: usize,
    ) -> Result<CheckLogs, ForgeError> {
        self.pipeline_logs(repository, check, lines)
    }

    fn rerun_check(
        &self,
        repository: &RepositoryRef,
        check: &PullRequestCheck,
        head: &str,
    ) -> Result<String, ForgeError> {
        self.rerun_pipeline(repository, check, head)
    }

    fn labels(&self, _repository: &RepositoryRef) -> Result<Vec<PullRequestLabel>, ForgeError> {
        Ok(Vec::new())
    }

    fn repository(&self, repository: &RepositoryRef) -> Result<RemoteRepository, ForgeError> {
        #[derive(Deserialize)]
        struct Link {
            href: String,
            #[serde(default)]
            name: String,
        }
        #[derive(Deserialize)]
        struct Links {
            html: Link,
            #[serde(default)]
            clone: Vec<Link>,
        }
        #[derive(Deserialize)]
        struct Repository {
            full_name: String,
            name: String,
            #[serde(default)]
            description: String,
            is_private: bool,
            links: Links,
        }
        let found: Repository = self.get(&format!(
            "{}?fields=full_name,name,description,is_private,links.html,links.clone",
            repository_path(repository)
        ))?;
        let clone_url = found
            .links
            .clone
            .into_iter()
            .find(|link| link.name == "https")
            .map(|link| link.href)
            .unwrap_or_else(|| format!("https://bitbucket.org/{}.git", found.full_name));
        Ok(RemoteRepository {
            forge: ForgeKind::Bitbucket,
            name: found.name,
            description: Some(found.description).filter(|text| !text.trim().is_empty()),
            web_url: found.links.html.href,
            clone_url,
            private: found.is_private,
            full_name: found.full_name,
        })
    }
}

/// An empty conflict list is mergeable; an unreadable one, unknown.
fn mergeability(conflicts: Option<Page<Value>>) -> Mergeability {
    match conflicts {
        Some(page) if page.values.is_empty() => Mergeability::Mergeable,
        Some(_) => Mergeability::Conflicting,
        None => Mergeability::Unknown,
    }
}

/// Whether the pull request conflicts after a read; an unreadable list keeps `previous`.
fn conflicts_after_read(previous: bool, conflicts: Option<Page<Value>>) -> bool {
    match mergeability(conflicts) {
        Mergeability::Conflicting => true,
        Mergeability::Mergeable => false,
        Mergeability::Unknown => previous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PULL_REQUEST: &str = "/repositories/acme/shop/pullrequests/3";

    #[test]
    fn line_counts_that_failed_to_read_are_read_again() {
        let api = crate::fake::FakeApi::start([(
            "GET /repositories/acme/shop/pullrequests/3",
            200,
            r#"{"id":3,"title":"Fix","state":"MERGED","updated_on":"2026-11-07T10:00:00+00:00",
                "source":{"branch":{"name":"fix"},"commit":{"hash":"1234567890ab"}},
                "destination":{"branch":{"name":"main"}}}"#,
        )]);
        let bitbucket = api.bitbucket();
        let repository = crate::fake::repository();
        let additions = || bitbucket.pull_request(&repository, 3).unwrap().additions;
        assert_eq!(additions(), 0);
        api.answer(
            &format!("GET {PULL_REQUEST}/diffstat?pagelen=50"),
            200,
            r#"{"values":[{"status":"modified","lines_added":4,"lines_removed":1}]}"#,
        );
        assert_eq!(additions(), 0, "not asked again at once");
        for extras in lock(&bitbucket.extras).values_mut() {
            extras.recount_at = Some(Instant::now());
        }
        assert_eq!(additions(), 4);
        let reads = |api: &crate::fake::FakeApi| {
            api.requests()
                .iter()
                .filter(|(request, _)| request.contains("diffstat"))
                .count()
        };
        assert_eq!(reads(&api), 2);
        assert_eq!(additions(), 4);
        assert_eq!(reads(&api), 2, "counted once per head");
    }

    #[test]
    fn a_conversation_reads_only_the_pull_request_and_its_comments() {
        let page = "https://bitbucket.org/acme/shop/pull-requests/3";
        let pull_request = json!({
            "id": 3, "title": "Fix", "state": "OPEN", "updated_on": "2026-11-07T10:00:00+00:00",
            "author": { "nickname": "ana" },
            "description": "Before ![](https://bitbucket.org/acme/shop/images/1.png){: data-layout='center' }",
            "summary": { "raw": "Before ![](https://bitbucket.org/acme/shop/images/1.png){: data-layout='center' }" },
            "links": { "html": { "href": page } },
            "source": { "branch": { "name": "fix" }, "commit": { "hash": "1234567890ab" } },
            "destination": { "branch": { "name": "main" } },
        })
        .to_string();
        let read = format!("GET {PULL_REQUEST}");
        let comments = format!("{read}/comments?pagelen=50");
        let more = format!("{comments}&page=2");
        let api = crate::fake::FakeApi::start([(read.as_str(), 200, pull_request.as_str())]);
        let first = json!({
            "values": [{
                "id": 7, "content": { "raw": "Cut off" }, "user": { "nickname": "bo" },
                "created_on": "2026-11-07T10:01:00+00:00",
                "inline": { "path": "a.rs", "from": null, "to": 4 },
                "links": { "html": { "href": format!("{page}#comment-7") } },
            }],
            "next": format!("{}{PULL_REQUEST}/comments?pagelen=50&page=2", api.url),
        });
        let second = json!({
            "values": [
                { "id": 8, "content": { "raw": "Same here" },
                  "created_on": "2026-11-07T10:02:00+00:00" },
                { "id": 9, "content": { "raw": "Gone" }, "deleted": true,
                  "created_on": "2026-11-07T10:03:00+00:00" },
            ],
        });
        api.answer(&comments, 200, &first.to_string());
        api.answer(&more, 200, &second.to_string());
        let (bitbucket, repository) = (api.bitbucket(), crate::fake::repository());
        let conversation = |comments| bitbucket.pull_request_conversation(&repository, 3, comments);
        let asked =
            || -> Vec<String> { api.requests().into_iter().map(|(asked, _)| asked).collect() };

        let described = conversation(false).unwrap();
        assert_eq!(asked(), [read.as_str()]);
        assert_eq!(described.review_threads, []);

        let whole = conversation(true).unwrap();
        let mut requests = asked().split_off(1);
        requests.sort();
        assert_eq!(requests, [read.as_str(), &comments, &more]);
        assert_eq!(whole.body, described.body);
        assert_eq!(whole.url, page);
        let urls: Vec<&str> = whole
            .review_threads
            .iter()
            .map(|thread| thread.comments[0].url.as_str())
            .collect();
        assert_eq!(urls, [format!("{page}#comment-7").as_str(), page]);

        api.answer(&format!("{read}?{WITH_STRATEGIES}"), 200, &pull_request);
        let detail = bitbucket.pull_request_detail(&repository, 3).unwrap();
        let summary = bitbucket.pull_request(&repository, 3).unwrap();
        let from_detail = PullRequestConversation {
            number: summary.number,
            url: summary.url,
            author: summary.author,
            body: detail.body,
            review_threads: detail.review_threads,
        };
        assert_eq!(whole, from_detail);

        api.answer(&comments, 403, "{}");
        assert!(matches!(
            conversation(true),
            Err(ForgeError::Forbidden { .. })
        ));
        assert_eq!(conversation(false), Ok(described));
        api.answer(&read, 404, "{}");
        assert_eq!(conversation(false), Err(ForgeError::NotFound));
    }

    #[test]
    fn submitting_a_review_posts_its_comments_again_and_drops_the_pending_ones() {
        let api = crate::fake::FakeApi::start([
            (
                "GET /repositories/acme/shop/pullrequests/3/comments?pagelen=50",
                200,
                r#"{"values":[
                    {"id":1,"content":{"raw":"Said"},"created_on":"2026-11-07T10:00:00+00:00"},
                    {"id":8,"content":{"raw":"Reply"},"created_on":"2026-11-07T10:02:00+00:00",
                        "parent":{"id":7},"pending":true},
                    {"id":7,"content":{"raw":"Why?"},"created_on":"2026-11-07T10:01:00+00:00",
                        "inline":{"path":"a.rs","from":null,"to":4},"pending":true}
                ]}"#,
            ),
            (
                "GET /repositories/acme/shop/pullrequests/3/tasks?pagelen=50",
                200,
                r#"{"values":[]}"#,
            ),
            (
                "POST /repositories/acme/shop/pullrequests/3/comments",
                201,
                r#"{"id":20}"#,
            ),
            (
                "DELETE /repositories/acme/shop/pullrequests/3/comments/7",
                204,
                "",
            ),
            (
                "POST /repositories/acme/shop/pullrequests/3/approve",
                200,
                "{}",
            ),
        ]);
        let submit = PullRequestAction::SubmitReview {
            verdict: ReviewVerdict::Approve,
            body: "All good".into(),
        };

        let done = api
            .bitbucket()
            .act(&crate::fake::repository(), 3, "3", &submit);

        assert_eq!(done, Ok(()), "a copy already gone is no failure");
        let changes: Vec<(String, String)> = api
            .requests()
            .into_iter()
            .filter(|(request, _)| !request.starts_with("GET"))
            .map(|(request, body)| {
                let (method, path) = request.split_once(' ').unwrap();
                let last = path.rsplit('/').next().unwrap();
                (format!("{method} {last}"), body)
            })
            .collect();
        let bodies: Vec<Value> = changes[..2]
            .iter()
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(
            bodies,
            [
                json!({ "content": { "raw": "Why?" }, "inline": { "path": "a.rs", "to": 4 } }),
                json!({ "content": { "raw": "Reply" }, "parent": { "id": 20 } }),
            ]
        );
        let order: Vec<&str> = changes
            .iter()
            .map(|(request, _)| request.as_str())
            .collect();
        assert_eq!(
            order,
            [
                "POST comments",
                "POST comments",
                "DELETE 8",
                "DELETE 7",
                "POST comments",
                "POST approve"
            ]
        );
    }

    /// Pending comments 7 and 9, the first with a task, and what a try sends.
    fn half_sent_review() -> (crate::fake::FakeApi, Bitbucket) {
        let api = crate::fake::FakeApi::start([
            (
                "GET /repositories/acme/shop/pullrequests/3/comments?pagelen=50",
                200,
                r#"{"values":[
                    {"id":7,"content":{"raw":"Why?"},"created_on":"2026-11-07T10:01:00+00:00",
                        "inline":{"path":"a.rs","from":null,"to":4},"pending":true},
                    {"id":9,"content":{"raw":"Reply"},"created_on":"2026-11-07T10:02:00+00:00",
                        "parent":{"id":7},"pending":true}
                ]}"#,
            ),
            (
                "GET /repositories/acme/shop/pullrequests/3/tasks?pagelen=50",
                200,
                r#"{"values":[{"id":5,"content":{"raw":"Test it"},"state":"UNRESOLVED",
                    "comment":{"id":7},"created_on":"2026-11-07T10:01:00+00:00","pending":true}]}"#,
            ),
            (
                "POST /repositories/acme/shop/pullrequests/3/comments",
                201,
                r#"{"id":20}"#,
            ),
        ]);
        let bitbucket = api.bitbucket();
        (api, bitbucket)
    }

    fn sent(api: &crate::fake::FakeApi, request: &str) -> Vec<Value> {
        api.requests()
            .iter()
            .filter(|(asked, _)| asked == request)
            .map(|(_, body)| serde_json::from_str(body).unwrap_or_default())
            .collect()
    }

    #[test]
    fn a_review_that_fails_halfway_goes_on_from_there() {
        let (api, bitbucket) = half_sent_review();
        let submit = || {
            bitbucket.act(
                &crate::fake::repository(),
                3,
                "3",
                &PullRequestAction::SubmitReview {
                    verdict: ReviewVerdict::Approve,
                    body: "All good".into(),
                },
            )
        };
        let comments = format!("POST {PULL_REQUEST}/comments");
        let texts = |api: &crate::fake::FakeApi| -> Vec<Value> {
            sent(api, &comments)
                .into_iter()
                .map(|body| body["content"]["raw"].clone())
                .collect()
        };

        api.answer(&format!("POST {PULL_REQUEST}/tasks"), 500, "{}");
        assert!(submit().is_err(), "its task is refused");
        assert_eq!(texts(&api), ["Why?"]);
        assert!(
            !api.requests()
                .iter()
                .any(|(asked, _)| asked.starts_with("DELETE")),
            "nothing is finished yet"
        );

        api.answer(&format!("POST {PULL_REQUEST}/tasks"), 201, "{}");
        api.answer(&format!("POST {PULL_REQUEST}/approve"), 500, "{}");
        assert!(submit().is_err(), "the vote is refused");
        assert_eq!(texts(&api), ["Why?", "Reply", "All good"]);
        assert_eq!(sent(&api, &comments)[1]["parent"]["id"], 20);

        api.answer(&format!("POST {PULL_REQUEST}/approve"), 200, "{}");
        assert_eq!(submit(), Ok(()));
        assert_eq!(texts(&api).len(), 3, "nothing is said twice");
        assert_eq!(sent(&api, &format!("POST {PULL_REQUEST}/tasks")).len(), 2);
    }

    #[test]
    fn a_comment_stays_while_a_reply_down_its_thread_does() {
        let (api, bitbucket) = half_sent_review();
        let pending = |id: u32, said: &str, parent: Option<u32>| {
            json!({ "id": id, "content": { "raw": said }, "pending": true,
                "created_on": format!("2026-11-07T10:{id:02}:00+00:00"),
                "parent": parent.map(|id| json!({ "id": id })) })
        };
        let values = json!({ "values": [
            pending(7, "Why?", None), pending(9, "Reply", Some(7)), pending(10, "Again", Some(9)),
        ] });
        api.answer(
            &format!("GET {PULL_REQUEST}/comments?pagelen=50"),
            200,
            &values.to_string(),
        );
        api.answer(&format!("GET {PULL_REQUEST}/tasks?pagelen=50"), 200, &{
            let task = json!({ "id": 5, "content": { "raw": "Test it" }, "state": "UNRESOLVED",
                "comment": { "id": 10 }, "created_on": "2026-11-07T10:01:00+00:00",
                "pending": true });
            json!({ "values": [task] }).to_string()
        });
        api.answer(&format!("POST {PULL_REQUEST}/tasks"), 500, "{}");
        let action = PullRequestAction::SubmitReview {
            verdict: ReviewVerdict::Comment,
            body: String::new(),
        };
        let done = bitbucket.act(&crate::fake::repository(), 3, "3", &action);
        assert!(done.is_err(), "the last one's task is refused");
        assert_eq!(
            sent(&api, &format!("POST {PULL_REQUEST}/comments")).len(),
            3
        );
        assert!(
            !api.requests()
                .iter()
                .any(|(asked, _)| asked.starts_with("DELETE"))
        );
    }

    #[test]
    fn a_reviews_own_words_are_corrected_and_not_taken_for_the_next_ones() {
        let (api, bitbucket) = half_sent_review();
        api.answer(
            &format!("GET {PULL_REQUEST}/comments?pagelen=50"),
            200,
            r#"{"values":[]}"#,
        );
        let act =
            |action: &PullRequestAction| bitbucket.act(&crate::fake::repository(), 3, "3", action);
        let submit = |body: &str| {
            act(&PullRequestAction::SubmitReview {
                verdict: ReviewVerdict::Approve,
                body: body.into(),
            })
        };
        let posted = || sent(&api, &format!("POST {PULL_REQUEST}/comments")).len();
        let approve = format!("POST {PULL_REQUEST}/approve");
        api.answer(&approve, 500, "{}");
        api.answer(&format!("PUT {PULL_REQUEST}/comments/20"), 200, "{}");
        assert!(submit("Good").is_err());
        assert!(submit("Good, but slow").is_err());
        assert_eq!(posted(), 1);
        assert_eq!(
            sent(&api, &format!("PUT {PULL_REQUEST}/comments/20")),
            [json!({ "content": { "raw": "Good, but slow" } })]
        );

        api.answer(&approve, 200, "{}");
        assert_eq!(
            act(&PullRequestAction::SetApproved { approved: true }),
            Ok(())
        );
        assert_eq!(submit("Good, but slow"), Ok(()));
        assert_eq!(posted(), 2, "it is another review");
    }

    #[test]
    fn discarding_a_review_deletes_replies_first() {
        let (api, bitbucket) = half_sent_review();
        let repository = crate::fake::repository();
        let discard = |ids: &[&str]| {
            let comments = ids.iter().map(|id| (*id).to_owned()).collect();
            bitbucket.act(
                &repository,
                3,
                "3",
                &PullRequestAction::DiscardReview { comments },
            )
        };
        let deleted = || -> Vec<String> {
            api.requests()
                .into_iter()
                .filter_map(|(asked, _)| asked.strip_prefix("DELETE ").map(str::to_owned))
                .collect()
        };
        let path = |id: u32| format!("{PULL_REQUEST}/comments/{id}");
        assert_eq!(discard(&["9"]), Ok(()));
        assert_eq!(deleted(), [path(9)], "one written since stays");
        assert_eq!(discard(&["7", "9"]), Ok(()));
        assert_eq!(deleted(), [9, 9, 7].map(path));
    }

    #[test]
    fn a_comment_edited_after_a_failed_review_is_published_as_it_is_now() {
        let (api, bitbucket) = half_sent_review();
        let submit = || {
            let action = PullRequestAction::SubmitReview {
                verdict: ReviewVerdict::Comment,
                body: String::new(),
            };
            bitbucket.act(&crate::fake::repository(), 3, "3", &action)
        };
        api.answer(&format!("POST {PULL_REQUEST}/tasks"), 500, "{}");
        assert!(submit().is_err());

        bitbucket.forget_credentials();
        api.answer(&format!("POST {PULL_REQUEST}/tasks"), 201, "{}");
        api.answer(&format!("PUT {PULL_REQUEST}/comments/20"), 200, "{}");
        api.answer(
            &format!("GET {PULL_REQUEST}/comments?pagelen=50"),
            200,
            r#"{"values":[{"id":7,"content":{"raw":"Why so?"},"pending":true,
                "created_on":"2026-11-07T10:01:00+00:00",
                "inline":{"path":"a.rs","from":null,"to":4}}]}"#,
        );
        assert_eq!(submit(), Ok(()));
        assert_eq!(
            sent(&api, &format!("POST {PULL_REQUEST}/comments")).len(),
            1,
            "the accounts were only read again"
        );
        assert_eq!(
            sent(&api, &format!("PUT {PULL_REQUEST}/comments/20")),
            [json!({ "content": { "raw": "Why so?" } })]
        );
    }

    #[test]
    fn a_review_that_failed_before_a_restart_is_told_from_what_bitbucket_has() {
        let (api, bitbucket) = half_sent_review();
        let comment = |id: u32, at: &str, user: &str, pending: bool| {
            json!({ "id": id, "content": { "raw": "Why?" }, "pending": pending,
                "created_on": format!("2026-11-07T{at}:00+00:00"), "user": { "uuid": user },
                "inline": { "path": "a.rs", "from": null, "to": 4 } })
        };
        let task = |id: u32, on: u32, pending: bool| {
            json!({ "id": id, "content": { "raw": "Test it" }, "state": "UNRESOLVED",
                "comment": { "id": on }, "created_on": "2026-11-07T10:01:00+00:00",
                "pending": pending })
        };
        let answer = |listing: &str, values: Vec<Value>| {
            let values = json!({ "values": values }).to_string();
            api.answer(
                &format!("GET {PULL_REQUEST}/{listing}?pagelen=50"),
                200,
                &values,
            );
        };
        answer(
            "comments",
            vec![
                comment(5, "10:00", "{1}", false),
                comment(7, "10:01", "{1}", true),
                comment(20, "10:05", "{1}", false),
            ],
        );
        answer("tasks", vec![task(5, 7, true), task(6, 20, false)]);
        let submit = || {
            let action = PullRequestAction::SubmitReview {
                verdict: ReviewVerdict::Comment,
                body: String::new(),
            };
            bitbucket.act(&crate::fake::repository(), 3, "3", &action)
        };
        assert_eq!(submit(), Ok(()));
        let posted = || sent(&api, &format!("POST {PULL_REQUEST}/comments")).len();
        assert_eq!(posted(), 0);
        assert!(sent(&api, &format!("POST {PULL_REQUEST}/tasks")).is_empty());

        answer(
            "comments",
            vec![
                comment(5, "10:00", "{1}", false),
                comment(8, "10:06", "{1}", true),
                comment(21, "10:07", "{2}", false),
            ],
        );
        assert_eq!(submit(), Ok(()));
        assert_eq!(posted(), 1, "neither an older one nor someone else's");
    }

    #[test]
    fn reviewers_are_found_by_name_and_asked_by_id() {
        let api = crate::fake::FakeApi::start([
            (
                "GET /workspaces/acme/members?pagelen=50",
                200,
                r#"{"values":[
                    {"user":{"uuid":"{1}","nickname":"ana","display_name":"Ana Lee"}},
                    {"user":{"uuid":"{2}","nickname":"ana","display_name":"Ana Ruiz"}},
                    {"user":{"uuid":"{3}","nickname":"bo","display_name":"Bo Chen"}}
                ]}"#,
            ),
            (
                "GET /repositories/acme/shop/pullrequests/3",
                200,
                r#"{"id":3,"title":"Fix","state":"OPEN","updated_on":"2026-11-07T10:00:00+00:00",
                    "source":{"branch":{"name":"fix"}},"destination":{"branch":{"name":"main"}},
                    "reviewers":[{"uuid":"{3}","nickname":"bo"}]}"#,
            ),
            ("PUT /repositories/acme/shop/pullrequests/3", 200, "{}"),
        ]);
        let bitbucket = api.bitbucket();
        let repository = crate::fake::repository();
        let ids = |query: &str| -> Vec<String> {
            bitbucket
                .reviewer_candidates(&repository, query)
                .unwrap()
                .into_iter()
                .map(|each| each.id)
                .collect()
        };
        assert_eq!(ids("ruiz"), ["{2}"]);
        let shares = |query: &str| {
            let found = bitbucket.reviewer_candidates(&repository, query).unwrap();
            found[0].shares_login
        };
        assert!(shares("ruiz"), "the other ana isn't among those found");
        assert!(!shares("bo"));
        assert_eq!(ids("@ana"), ["{1}", "{2}"]);
        assert_eq!(api.requests().len(), 1, "the members are kept");

        let action = PullRequestAction::RequestReviewers {
            ids: vec!["{2}".into()],
        };
        bitbucket.act(&repository, 3, "3", &action).unwrap();
        let (_, body) = api.requests().pop().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "reviewers": [{ "uuid": "{3}" }, { "uuid": "{2}" }] })
        );
    }

    #[test]
    fn a_merge_bitbucket_has_not_finished_is_followed() {
        let path = "/repositories/acme/shop/pullrequests/3";
        let read = format!("GET {path}?{WITH_STRATEGIES}");
        let task = format!("{path}/merge/task-status/9");
        let asked = format!("GET {task}");
        let merge = |first: Option<(u16, &str)>, status: u16, then: &str| {
            let api = crate::fake::FakeApi::start([
                (
                    read.as_str(),
                    200,
                    r#"{"id":3,"title":"Fix","state":"OPEN","updated_on":"2026-11-07T10:00:00+00:00",
                        "source":{"branch":{"name":"fix"}},"destination":{"branch":{"name":"main"}}}"#,
                ),
                (asked.as_str(), status, then),
            ]);
            api.answer(
                &format!("POST {path}/merge"),
                202,
                &format!("{}{task}", api.url),
            );
            if let Some((status, first)) = first {
                api.answer_once(&asked, status, first);
            }
            let action = PullRequestAction::Merge {
                method: MergeMethod::Merge,
            };
            let done = api
                .bitbucket()
                .act(&crate::fake::repository(), 3, "3", &action);
            let polls = api
                .requests()
                .iter()
                .filter(|(request, _)| *request == asked)
                .count();
            (done, polls)
        };
        let pending = (200, r#"{"task_status":"PENDING"}"#);
        for first in [
            pending,
            (200, r#"{"task_status":"PENDING","error":null}"#),
            (408, ""),
            (503, ""),
        ] {
            assert_eq!(
                merge(Some(first), 200, r#"{"task_status":"SUCCESS"}"#),
                (Ok(()), 2)
            );
        }
        for (status, unknown) in [(404, "{}"), (429, "{}"), (200, "{}")] {
            assert_eq!(merge(None, status, unknown), (Ok(()), 1));
        }
        assert_eq!(
            merge(None, 403, r#"{"error":{"message":"Branch restricted"}}"#),
            (
                Err(ForgeError::Forbidden {
                    message: "Branch restricted".into(),
                    scopes: Vec::new(),
                }),
                1
            )
        );
        assert_eq!(
            merge(
                None,
                200,
                r#"{"task_status":"PENDING","queued_pullrequest":{"id":3}}"#
            ),
            (Ok(()), 1)
        );
        assert_eq!(
            merge(
                Some(pending),
                400,
                r#"{"type":"error","error":{"message":"A build failed"}}"#
            ),
            (Err(ForgeError::Rejected("A build failed".into())), 2)
        );
    }

    #[test]
    fn members_past_the_first_pages_are_read_once_for_all_who_ask() {
        let api = crate::fake::FakeApi::start([]);
        for page in 1..=12 {
            let path = match page {
                1 => "/workspaces/acme/members?pagelen=50".to_owned(),
                _ => format!("/workspaces/acme/members?page={page}"),
            };
            let mut body = json!({ "values": [
                { "user": { "uuid": format!("{{{page}}}"), "nickname": format!("dev{page}") } },
            ] });
            if page < 12 {
                body["next"] = json!(format!(
                    "{}/workspaces/acme/members?page={}",
                    api.url,
                    page + 1
                ));
            }
            api.answer(&format!("GET {path}"), 200, &body.to_string());
        }
        let bitbucket = api.bitbucket();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let found = bitbucket
                        .reviewer_candidates(&crate::fake::repository(), "")
                        .unwrap();
                    assert_eq!(found.len(), 12);
                });
            }
        });
        assert_eq!(api.requests().len(), 12);
    }

    #[test]
    fn members_that_cannot_be_read_hold_nobody_back() {
        let api =
            crate::fake::FakeApi::start([("GET /workspaces/acme/members?pagelen=50", 401, "{}")]);
        let (answered, answer) = std::sync::mpsc::channel();
        let bitbucket = api.bitbucket();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let read = bitbucket.reviewer_candidates(&crate::fake::repository(), "");
                answered.send(read).unwrap();
            }
        });
        for _ in 0..2 {
            let read = answer.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(read, Err(ForgeError::Unauthorized));
        }
    }

    #[test]
    fn the_author_is_not_asked_but_who_shares_their_login_is() {
        let api = crate::fake::FakeApi::start([
            (
                "GET /repositories/acme/shop/pullrequests/3",
                200,
                r#"{"id":3,"title":"Fix","state":"OPEN","updated_on":"2026-11-07T10:00:00+00:00",
                    "source":{"branch":{"name":"fix"}},"destination":{"branch":{"name":"main"}},
                    "author":{"uuid":"{1}","nickname":"ana"},"reviewers":[]}"#,
            ),
            ("PUT /repositories/acme/shop/pullrequests/3", 200, "{}"),
        ]);
        let bitbucket = api.bitbucket();
        let ask = |id: &str| {
            let action = PullRequestAction::RequestReviewers {
                ids: vec![id.into()],
            };
            bitbucket.act(&crate::fake::repository(), 3, "3", &action)
        };
        assert_eq!(ask("{1}"), Err(ForgeError::AuthorAsReviewer));
        ask("{2}").unwrap();
        assert_eq!(
            sent(&api, "PUT /repositories/acme/shop/pullrequests/3"),
            [json!({ "reviewers": [{ "uuid": "{2}" }] })]
        );
    }

    #[test]
    fn a_reviewer_is_removed_by_id_whoever_shares_their_login() {
        let api = crate::fake::FakeApi::start([
            (
                "GET /repositories/acme/shop/pullrequests/3",
                200,
                r#"{"id":3,"title":"Fix","state":"OPEN","updated_on":"2026-11-07T10:00:00+00:00",
                    "source":{"branch":{"name":"fix"}},"destination":{"branch":{"name":"main"}},
                    "reviewers":[{"uuid":"{1}","nickname":"ana"},{"uuid":"{3}","nickname":"ana"}]}"#,
            ),
            ("PUT /repositories/acme/shop/pullrequests/3", 200, "{}"),
        ]);
        let bitbucket = api.bitbucket();
        let act = |action| bitbucket.act(&crate::fake::repository(), 3, "3", &action);
        let remove = |id: &str| PullRequestAction::RemoveReviewers {
            names: vec![id.into()],
        };
        let ids: Vec<String> = bitbucket
            .reviewers(&crate::fake::repository(), 3)
            .unwrap()
            .into_iter()
            .map(|reviewer| reviewer.id)
            .collect();
        assert_eq!(ids, ["{1}", "{3}"]);
        assert!(matches!(act(remove("ana")), Err(ForgeError::SameName(_))));
        act(remove("{3}")).unwrap();
        assert_eq!(
            sent(&api, "PUT /repositories/acme/shop/pullrequests/3"),
            [json!({ "reviewers": [{ "uuid": "{1}" }] })]
        );
    }

    #[test]
    fn a_draft_change_sends_nothing_else() {
        let path = "/repositories/acme/shop/pullrequests/3";
        let put = format!("PUT {path}");
        let api = crate::fake::FakeApi::start([(put.as_str(), 200, "{}")]);
        for draft in [true, false] {
            api.bitbucket()
                .act(
                    &crate::fake::repository(),
                    3,
                    "3",
                    &PullRequestAction::SetDraft { draft },
                )
                .unwrap();
        }
        let sent_alone = [true, false].map(|draft| json!({ "draft": draft }));
        assert_eq!(sent(&api, &put), sent_alone);
        assert_eq!(api.requests().len(), 2);
    }

    #[test]
    fn nothing_is_sent_when_a_reviewer_is_not_identified() {
        let path = "/repositories/acme/shop/pullrequests/3";
        let api = crate::fake::FakeApi::start([(format!("PUT {path}").as_str(), 200, "{}")]);
        let add = PullRequestAction::RequestReviewers {
            ids: vec!["{4}".into()],
        };
        let remove = PullRequestAction::RemoveReviewers {
            names: vec!["{2}".into()],
        };
        for unknown in [
            r#"{"id":3,"reviewers":[{"uuid":"{2}"},{"nickname":"bo"}]}"#,
            r#"{"id":3}"#,
        ] {
            api.answer(&format!("GET {path}"), 200, unknown);
            assert_eq!(
                api.bitbucket().reviewers(&crate::fake::repository(), 3),
                Err(ForgeError::UnknownReviewers)
            );
            for action in [&add, &remove] {
                let done = api
                    .bitbucket()
                    .act(&crate::fake::repository(), 3, "3", action);
                assert_eq!(done, Err(ForgeError::UnknownReviewers));
            }
        }
        let requests = api.requests();
        assert_eq!(requests.len(), 6);
        assert!(
            requests
                .iter()
                .all(|(request, _)| request.starts_with("GET "))
        );
    }

    #[test]
    fn reviewer_changes_on_a_pull_request_take_turns() {
        let path = "/repositories/acme/shop/pullrequests/3";
        let api = crate::fake::FakeApi::start([
            (
                format!("GET {path}").as_str(),
                200,
                r#"{"id":3,"reviewers":[{"uuid":"{2}"}]}"#,
            ),
            (format!("PUT {path}").as_str(), 200, "{}"),
        ]);
        let bitbucket = api.bitbucket();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for turn in 0..8 {
                let (bitbucket, start) = (&bitbucket, &start);
                scope.spawn(move || {
                    let action = PullRequestAction::RequestReviewers {
                        ids: vec![format!("{{1{turn}}}")],
                    };
                    start.wait();
                    bitbucket
                        .act(&crate::fake::repository(), 3, "3", &action)
                        .unwrap();
                });
            }
        });
        let requests = api.requests();
        assert_eq!(requests.len(), 16);
        for turn in requests.chunks(2) {
            assert!(turn[0].0.starts_with("GET ") && turn[1].0.starts_with("PUT "));
        }
    }

    #[test]
    fn a_reviewer_change_does_not_wait_for_another_pull_requests() {
        let api = crate::fake::FakeApi::start([]);
        for number in [3, 4] {
            let path = format!("/repositories/acme/shop/pullrequests/{number}");
            api.answer(&format!("GET {path}"), 200, r#"{"reviewers":[]}"#);
            api.answer(&format!("PUT {path}"), 200, "{}");
        }
        let bitbucket = Arc::new(api.bitbucket());
        let (answered, answer) = std::sync::mpsc::channel();
        let ask = |number: u32| {
            let (bitbucket, answered) = (bitbucket.clone(), answered.clone());
            std::thread::spawn(move || {
                let action = PullRequestAction::RequestReviewers {
                    ids: vec!["{2}".into()],
                };
                let done = bitbucket.act(
                    &crate::fake::repository(),
                    number,
                    &number.to_string(),
                    &action,
                );
                answered.send((number, done)).unwrap();
            });
        };
        let turn = bitbucket.changing_reviewers(&crate::fake::repository(), 3);
        let held = lock(&turn);
        ask(3);
        // The map's, this one, and the one of the change that waits.
        while Arc::strong_count(&turn) < 3 {
            std::thread::yield_now();
        }
        ask(4);
        let next = || answer.recv_timeout(Duration::from_secs(10));
        assert_eq!(next(), Ok((4, Ok(()))));
        drop(held);
        assert_eq!(next(), Ok((3, Ok(()))));
    }

    #[test]
    fn a_new_pull_request_asks_the_default_reviewers_but_never_its_author() {
        let created = r#"{"id":3,"title":"Fix","state":"OPEN","updated_on":"2026-11-07T10:00:00+00:00",
            "source":{"branch":{"name":"fix"}},"destination":{"branch":{"name":"main"}}}"#;
        let open = |status: u16| {
            let api = crate::fake::FakeApi::start([
                (
                    "GET /repositories/acme/shop/effective-default-reviewers?pagelen=50",
                    200,
                    r#"{"values":[{"user":{"uuid":"{1}"}},{"user":{"uuid":"{2}"}}]}"#,
                ),
                ("GET /user", 200, r#"{"uuid":"{1}","nickname":"ana"}"#),
                ("POST /repositories/acme/shop/pullrequests", status, created),
            ]);
            let request = NewPullRequest {
                head: "fix".into(),
                base: "main".into(),
                title: "Fix".into(),
                body: String::new(),
                draft: false,
            };
            let opened = api
                .bitbucket()
                .create_pull_request(&crate::fake::repository(), &request);
            let asked: Vec<Value> = api
                .requests()
                .iter()
                .filter(|(request, _)| request.ends_with("/pullrequests"))
                .map(|(_, body)| serde_json::from_str::<Value>(body).unwrap()["reviewers"].clone())
                .collect();
            (opened.is_ok(), asked)
        };
        assert_eq!(open(201), (true, vec![json!([{ "uuid": "{2}" }])]));
        assert_eq!(
            open(400),
            (false, vec![json!([{ "uuid": "{2}" }]), json!([])]),
            "refused with them, it is asked for without them"
        );
    }

    #[test]
    fn a_failed_conflicts_read_keeps_the_cached_answer() {
        assert!(conflicts_after_read(true, None));
        assert!(!conflicts_after_read(false, None));
    }

    #[test]
    fn credentials_round_trip_and_refuse_unsafe_values() {
        let credentials = BitbucketCredentials {
            email: "ana@example.com".into(),
            token: "ATATT3x-abc".into(),
        };
        assert_eq!(
            BitbucketCredentials::decode(&credentials.encode()),
            Some(credentials.clone())
        );
        assert_eq!(BitbucketCredentials::decode("ana@example.com\n"), None);
        assert_eq!(
            BitbucketCredentials::decode("ana@example.com\nto ken"),
            None
        );
        assert_eq!(
            credentials.header(),
            format!("Basic {}", BASE64.encode("ana@example.com:ATATT3x-abc"))
        );
        assert!(!format!("{credentials:?}").contains("ATATT"));
    }

    #[test]
    fn encodes_branch_filters() {
        assert_eq!(
            filter_literal(r#"fix/"quoted"\x"#),
            r#""fix/\"quoted\"\\x""#
        );
        assert_eq!(
            encode("source.branch.name = \"a b\""),
            "source.branch.name%20%3D%20%22a%20b%22"
        );
    }

    fn from_repository(id: u32, source: Option<&str>) -> RawPullRequest {
        serde_json::from_value(json!({
            "id": id, "title": "Fix totals", "state": "OPEN",
            "source": {
                "branch": {"name": "master"},
                "repository": source.map(|full_name| json!({"full_name": full_name}))
            },
            "destination": {"branch": {"name": "master"}, "repository": {"full_name": "acme/shop"}},
            "updated_on": "2026-11-07T10:00:00.000000+00:00"
        }))
        .unwrap()
    }

    #[test]
    fn a_branch_matches_only_pull_requests_from_the_repository_itself() {
        assert_eq!(
            branch_filter("acme/shop", "master"),
            r#"source.repository.full_name = "acme/shop" AND source.branch.name = "master""#
        );
        let fork = from_repository(86, Some("test-user/shop"));
        let deleted_fork = from_repository(87, None);
        let own = from_repository(90, Some("Acme/Shop"));
        assert!(own_pull_request(&[fork.clone(), deleted_fork.clone()], "acme/shop").is_none());
        let found = own_pull_request(&[fork, deleted_fork, own], "acme/shop").map(|raw| raw.id);
        assert_eq!(found, Some(90));
    }

    fn reply(status: u16, text: &str, granted: &str) -> Reply {
        Reply {
            status,
            text: text.into(),
            retry_after: None,
            granted: Some(granted.into()),
            accepted: Some("write:pullrequest:bitbucket".into()),
            location: None,
        }
    }

    #[test]
    fn reads_each_kind_of_refusal() {
        let reads = "read:user:bitbucket, read:pullrequest:bitbucket";
        let scopes = r#"{"type":"error","error":{"message":"Your credentials lack one or more required privilege scopes.","detail":{"granted":["read:user:bitbucket"],"required":["write:pullrequest:bitbucket"]}}}"#;
        assert_eq!(
            reply(403, scopes, reads).into_result(),
            Err(ForgeError::Forbidden {
                message: "Your credentials lack one or more required privilege scopes.".into(),
                scopes: vec!["write:pullrequest:bitbucket".into()],
            })
        );
        let access =
            r#"{"type":"error","error":{"message":"You do not have access to this repository."}}"#;
        assert_eq!(
            reply(403, access, reads).into_result(),
            Err(ForgeError::Forbidden {
                message: "You do not have access to this repository.".into(),
                scopes: vec!["write:pullrequest:bitbucket".into()],
            })
        );
        assert_eq!(
            reply(403, access, "write:pullrequest:bitbucket").into_result(),
            Err(ForgeError::Forbidden {
                message: "You do not have access to this repository.".into(),
                scopes: Vec::new(),
            })
        );
        let conflict = r#"{"type":"error","error":{"message":"Conflict"}}"#;
        assert_eq!(
            reply(409, conflict, reads).into_result(),
            Err(ForgeError::Conflict("Conflict".into()))
        );
        assert_eq!(
            reply(401, "", reads).into_result(),
            Err(ForgeError::Unauthorized)
        );
        assert_eq!(
            reply(404, "", reads).into_result(),
            Err(ForgeError::NotFound)
        );
        assert_eq!(reply(201, "{}", reads).into_result(), Ok("{}".into()));
    }

    #[test]
    fn reads_bitbucket_refusals() {
        assert_eq!(
            rejection_message(
                r#"{"type":"error","error":{"message":"Nope","detail":"Not allowed"}}"#,
                403
            ),
            "Nope: Not allowed"
        );
        assert_eq!(rejection_message("<html>", 400), "HTTP 400");
    }
}
