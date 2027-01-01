//! Forge adapters. Each one reads pull requests from one code host and returns them in
//! hoshi-core's shape, so nothing above this crate knows which host it talks to.
//! One module per forge; no forge module imports another. Jira's issues are read here too.

mod bitbucket;
#[cfg(test)]
mod fake;
mod github;
mod jira;
mod remote;

pub use bitbucket::{
    Bitbucket, BitbucketAccess, BitbucketCredentials, PIPELINE_SCOPES, REQUIRED_SCOPES,
    create_token_url,
};
pub use github::GitHub;
use hoshi_core::{
    DiffFile, ForgeKind, PullRequest, PullRequestAction, PullRequestCheck, PullRequestDetail,
    PullRequestLabel, RemoteRepository, ReviewThread, ReviewerCandidate,
};
pub use jira::{
    IssueTracker, JIRA_ORDER_SCOPES, JIRA_SCOPES, Jira, JiraCredentials, is_key as is_issue_key,
    parse_issue_url, place_pictures,
};
pub use remote::{
    RepositoryRef, parse_pull_request_url, parse_remote, parse_repository_name,
    parse_repository_page,
};

/// A file a pull request changes, with its patch when the forge sends one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestFile {
    pub file: DiffFile,
    /// Hunks only, without file headers. `None` for binaries and very large diffs.
    pub patch: Option<String>,
}

/// What a pull request says, without the rest of its detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestConversation {
    pub number: u32,
    pub url: String,
    pub author: Option<String>,
    /// Markdown.
    pub body: String,
    /// The comments on its files and the general ones.
    pub review_threads: Vec<ReviewThread>,
}

/// What ran behind a check: the steps that failed, or the last one when none did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLogs {
    /// In the forge's words.
    pub result: Option<String>,
    pub steps: Vec<StepLog>,
    /// Steps that failed too, whose logs were not read.
    pub also_failed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepLog {
    pub name: String,
    pub result: Option<String>,
    /// The end of what it wrote.
    pub log: Option<String>,
    /// `log` is missing its start.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeError {
    #[error("not signed in to the forge")]
    Unauthorized,
    #[error("rate limited for {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },
    #[error("repository not found or not visible")]
    NotFound,
    /// The account or its token may not do this. `scopes` names the token scopes the forge
    /// asked for, when it said; none means the account itself lacks access.
    #[error("forbidden: {message}")]
    Forbidden {
        message: String,
        scopes: Vec<String>,
    },
    /// The change clashes with the repository's state, with the forge's reason.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The forge understood the request and refused it, with its reason.
    #[error("refused: {0}")]
    Rejected(String),
    /// Several reviewers go by this name, so it doesn't tell which to remove.
    #[error("several reviewers are named {0}")]
    SameName(String),
    /// The forge didn't tell who every reviewer is, and the change would remove the others.
    #[error("not every reviewer is known")]
    UnknownReviewers,
    #[error("a pull request's author can't review it")]
    AuthorAsReviewer,
    #[error("network error: {0}")]
    Network(String),
    #[error("unexpected response: {0}")]
    Unexpected(String),
}

/// A pull request to open, from `head` into `base`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPullRequest {
    pub head: String,
    pub base: String,
    pub title: String,
    /// Markdown.
    pub body: String,
    pub draft: bool,
}

pub trait Forge: Send + Sync {
    fn kind(&self) -> ForgeKind;

    /// The signed-in account's login.
    fn viewer(&self) -> Result<String, ForgeError>;

    /// Drops credentials read earlier, so the next request reads them again.
    fn forget_credentials(&self) {}

    /// The most recently updated pull request whose head is `branch`. `None` when there is
    /// none, or when `branch` is the repository's default branch.
    fn pull_request_for_branch(
        &self,
        repository: &RepositoryRef,
        branch: &str,
    ) -> Result<Option<PullRequest>, ForgeError>;

    /// The pull request numbered `number`.
    fn pull_request(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<PullRequest, ForgeError>;

    /// Pull requests whose number, title or branch match `query`, most recently updated
    /// first; with an empty query, the most recently updated ones.
    fn search_pull_requests(
        &self,
        repository: &RepositoryRef,
        query: &str,
    ) -> Result<Vec<PullRequest>, ForgeError>;

    /// Description, reviewers, labels, checks, review threads and timeline.
    fn pull_request_detail(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<PullRequestDetail, ForgeError>;

    /// The description of a pull request and, with `comments`, all of them: it fails when
    /// they can't be read.
    fn pull_request_conversation(
        &self,
        _repository: &RepositoryRef,
        _number: u32,
        _comments: bool,
    ) -> Result<PullRequestConversation, ForgeError> {
        Err(ForgeError::Rejected(
            "hoshi reads no conversation alone here".into(),
        ))
    }

    /// The files a pull request changes, with their patches.
    fn pull_request_files(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Vec<PullRequestFile>, ForgeError>;

    /// Makes a change the user asked for. `forge_id` is [`PullRequestDetail::forge_id`].
    fn act(
        &self,
        repository: &RepositoryRef,
        number: u32,
        forge_id: &str,
        action: &PullRequestAction,
    ) -> Result<(), ForgeError>;

    /// Opens a pull request; `head` must be pushed already.
    fn create_pull_request(
        &self,
        repository: &RepositoryRef,
        pull_request: &NewPullRequest,
    ) -> Result<PullRequest, ForgeError>;

    /// Accounts that can be asked to review, matching `query`.
    fn reviewer_candidates(
        &self,
        repository: &RepositoryRef,
        query: &str,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError>;

    /// Who is asked to review a pull request, told apart by id.
    fn reviewers(
        &self,
        _repository: &RepositoryRef,
        _number: u32,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError> {
        Err(ForgeError::Rejected(
            "hoshi can't tell reviewers apart here".into(),
        ))
    }

    /// The end of the logs behind `check`, `lines` in all.
    fn check_logs(
        &self,
        _repository: &RepositoryRef,
        _check: &PullRequestCheck,
        _lines: usize,
    ) -> Result<CheckLogs, ForgeError> {
        Err(ForgeError::Rejected("hoshi reads no logs here".into()))
    }

    /// Runs what is behind `check` again, if it ran on the commit `head`; the new run's page.
    fn rerun_check(
        &self,
        _repository: &RepositoryRef,
        _check: &PullRequestCheck,
        _head: &str,
    ) -> Result<String, ForgeError> {
        Err(ForgeError::Rejected("hoshi runs no checks here".into()))
    }

    /// Every label the repository defines.
    fn labels(&self, repository: &RepositoryRef) -> Result<Vec<PullRequestLabel>, ForgeError>;

    /// The repository's name, description and clone URL.
    fn repository(&self, repository: &RepositoryRef) -> Result<RemoteRepository, ForgeError>;
}
