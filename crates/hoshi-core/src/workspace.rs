use crate::{PullRequest, PullRequestState};
use serde::{Deserialize, Serialize};

/// Where hoshi can open a thread's folder: a code editor, or the system's file manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Editor {
    Vscode,
    Cursor,
    Windsurf,
    Zed,
    Idea,
    Webstorm,
    Pycharm,
    Goland,
    Rider,
    Clion,
    Phpstorm,
    Rubymine,
    Rustrover,
    /// File Explorer, Finder or the desktop's file manager; always there.
    FileManager,
}

impl Editor {
    /// The code editors, which are only offered when installed.
    pub const CODE_EDITORS: [Self; 13] = [
        Self::Vscode,
        Self::Cursor,
        Self::Windsurf,
        Self::Zed,
        Self::Idea,
        Self::Webstorm,
        Self::Pycharm,
        Self::Goland,
        Self::Rider,
        Self::Clion,
        Self::Phpstorm,
        Self::Rubymine,
        Self::Rustrover,
    ];

    /// The command a code editor installs on the `PATH`; `None` for the file manager.
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::Vscode => Some("code"),
            Self::Cursor => Some("cursor"),
            Self::Windsurf => Some("windsurf"),
            Self::Zed => Some("zed"),
            Self::Idea => Some("idea"),
            Self::Webstorm => Some("webstorm"),
            Self::Pycharm => Some("pycharm"),
            Self::Goland => Some("goland"),
            Self::Rider => Some("rider"),
            Self::Clion => Some("clion"),
            Self::Phpstorm => Some("phpstorm"),
            Self::Rubymine => Some("rubymine"),
            Self::Rustrover => Some("rustrover"),
            Self::FileManager => None,
        }
    }
}

/// How much a set of changes adds up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangesSummary {
    pub files: u32,
    pub additions: u32,
    pub deletions: u32,
}

/// What the commits of a thread's branch changed since it left its base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchChanges {
    /// The branch they are on; `None` on a detached HEAD.
    pub branch: Option<String>,
    /// The ref it is compared with, such as `origin/main`.
    pub base: String,
    /// The commit the branch is at.
    pub head: String,
    pub summary: ChangesSummary,
}

/// Shorter than any hash a forge shortens to, so an empty or odd one matches nothing.
const MIN_SHORT_HASH: usize = 7;

impl BranchChanges {
    /// What the branch still has to give: nothing once a pull request merged the commit it is
    /// at, even squashed, which git alone can't tell. Bitbucket names that commit by a short hash.
    pub fn still_to_merge(&self, pull_request: Option<&PullRequest>) -> Self {
        let merged = pull_request.is_some_and(|pull_request| {
            pull_request.state == PullRequestState::Merged
                && pull_request
                    .head_sha
                    .as_deref()
                    .is_some_and(|head| head.len() >= MIN_SHORT_HASH && self.head.starts_with(head))
        });
        let mut changes = self.clone();
        if merged {
            changes.summary = ChangesSummary {
                files: 0,
                additions: 0,
                deletions: 0,
            };
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ForgeKind;

    #[test]
    fn a_branch_merged_where_it_stands_has_nothing_left_to_give() {
        let changes = BranchChanges {
            branch: Some("fix/cache-key".into()),
            base: "origin/main".into(),
            head: "3f9a1c20b7d4e6f8a1b2c3d4e5f60718293a4b5c".into(),
            summary: ChangesSummary {
                files: 2,
                additions: 5,
                deletions: 1,
            },
        };
        let pull_request = |state, head: &str| PullRequest {
            forge: ForgeKind::Github,
            number: 42,
            title: "Fix cache key".into(),
            url: "https://github.com/acme/shop/pull/42".into(),
            author: None,
            head_branch: "fix/cache-key".into(),
            head_sha: Some(head.into()),
            base_branch: "main".into(),
            state,
            checks: None,
            unresolved_comments: 0,
            open_tasks: 0,
            changes_requested: false,
            turn: None,
            conflicts: false,
            additions: 5,
            deletions: 1,
            updated_at: "2026-12-08T12:00:00Z".into(),
        };
        let files = |state, head| {
            changes
                .still_to_merge(Some(&pull_request(state, head)))
                .summary
                .files
        };
        let head = changes.head.as_str();
        assert_eq!(files(PullRequestState::Merged, head), 0);
        assert_eq!(
            files(PullRequestState::Merged, &head[..12]),
            0,
            "Bitbucket's"
        );
        assert_eq!(files(PullRequestState::Merged, ""), 2);
        assert_eq!(files(PullRequestState::Merged, "0123456789ab"), 2);
        assert_eq!(files(PullRequestState::Open, head), 2);
    }
}
