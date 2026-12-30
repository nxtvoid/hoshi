//! Issues of a tracker, such as Jira, that threads work on.

use serde::{Deserialize, Serialize};

/// Where a status stands on the board, whatever a project calls it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IssueStage {
    #[default]
    ToDo,
    InProgress,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueStatus {
    pub name: String,
    pub stage: IssueStage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    /// Such as `SHOP-142`.
    pub key: String,
    pub title: String,
    pub url: String,
    pub status: IssueStatus,
    /// What the project calls its kind: Bug, Task, Story.
    pub kind: Option<String>,
    /// The picture of its kind: the tracker's id for it, then the file hoshi keeps it in.
    #[serde(default)]
    pub kind_icon: Option<String>,
    pub priority: Option<String>,
    pub assignee: Option<String>,
    pub updated_at: String,
}

/// A move the issue's workflow offers from where it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueMove {
    pub id: String,
    pub name: String,
    pub to: IssueStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueComment {
    pub id: String,
    pub author: Option<String>,
    /// Markdown.
    pub body: String,
    pub created_at: String,
    /// Only the team sees it, not the customer who opened the request.
    pub internal: bool,
    /// The comment that started the thread it answers in; it may be gone or too old to be read.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// The signed-in account wrote it.
    #[serde(default)]
    pub mine: bool,
    /// Like [`IssueDetail::description_locked`].
    #[serde(default)]
    pub locked: bool,
}

impl IssueComment {
    /// The comment that starts its thread: itself, or the one it answers.
    pub fn thread(&self) -> &str {
        self.reply_to.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueAttachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueParent {
    pub key: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subtask {
    pub key: String,
    pub title: String,
    pub status: IssueStatus,
}

/// What an update on a watched issue told the agent, for the UI to name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueUpdate {
    pub key: String,
    /// Comments since the last update.
    pub comments: u32,
    /// It was deleted, or the account no longer sees it.
    pub gone: bool,
    /// The watch ended with this update.
    pub stopped: bool,
}

/// The issue a thread's agent waits for comments on, and what it was told so far. Kept across
/// restarts, so comments from while hoshi was closed still wake the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueWatch {
    pub site: String,
    /// The id of the account it was asked with. Another one sees other comments, and other
    /// ones are its own.
    #[serde(default)]
    pub account: String,
    pub key: String,
    /// The ids of the comments last read, which are the latest ones.
    pub told: Vec<String>,
    /// When the oldest of them was made, if there are older ones, which aren't news when a
    /// deleted comment brings them back into the latest. RFC 3339.
    pub since: Option<String>,
    /// Updates since the agent asked to watch it.
    pub wakes: u32,
}

/// An account an issue can be assigned to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuePerson {
    pub id: String,
    pub name: String,
}

/// What the signed-in account may do to an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuePermissions {
    pub comment: bool,
    pub edit: bool,
    pub assign: bool,
    /// Its own ones only, as the next.
    #[serde(default)]
    pub edit_comments: bool,
    #[serde(default)]
    pub delete_comments: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetail {
    pub issue: Issue,
    /// Markdown.
    pub description: String,
    /// The description holds what Markdown can't say, so writing it again would lose it.
    pub description_locked: bool,
    pub reporter: Option<String>,
    pub labels: Vec<String>,
    pub sprint: Option<String>,
    pub parent: Option<IssueParent>,
    /// In the order Jira ranks them.
    #[serde(default)]
    pub subtasks: Vec<Subtask>,
    /// Jira didn't tell the order of all of them.
    #[serde(default)]
    pub subtasks_unranked: bool,
    /// Empty when the account can't move it.
    pub moves: Vec<IssueMove>,
    pub attachments: Vec<IssueAttachment>,
    /// The latest ones, oldest first.
    pub comments: Vec<IssueComment>,
    pub older_comments: u32,
    /// A customer can read its comments unless they are internal.
    pub has_customer: bool,
    pub allowed: IssuePermissions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueAction {
    Comment {
        /// Markdown.
        body: String,
        /// The customer reads it too; one more comment where there is no customer.
        to_customer: bool,
        /// The comment that starts the thread it answers in, by its id.
        reply_to: Option<String>,
    },
    EditComment {
        id: String,
        /// Markdown.
        body: String,
    },
    DeleteComment {
        id: String,
    },
    /// By [`IssueMove::id`].
    Move {
        id: String,
    },
    /// By [`IssuePerson::id`]; `None` leaves it without anyone.
    Assign {
        person: Option<String>,
    },
    Edit {
        title: Option<String>,
        /// Markdown.
        description: Option<String>,
    },
    /// Every subtask of it, by key, first to last.
    OrderSubtasks {
        subtasks: Vec<String>,
    },
}

/// An issue to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIssue {
    pub project: String,
    /// One of the project's kinds, by name; its first one without it.
    pub kind: Option<String>,
    pub title: String,
    /// Markdown.
    pub description: String,
    pub parent: Option<String>,
}

/// The account an issue tracker is connected with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerAccount {
    /// The site's host, such as `acme.atlassian.net`.
    pub site: String,
    pub name: String,
}

const BRANCH_TITLE_CHARS: usize = 40;

/// The branch a thread on the issue starts: its key, so Jira links the work to it, then its
/// title in words.
pub fn issue_branch(key: &str, title: &str) -> String {
    let mut words = String::new();
    for word in title
        .split(|c: char| !c.is_alphanumeric())
        .map(plain)
        .filter(|word| !word.is_empty())
    {
        if !words.is_empty() && words.len() + word.len() >= BRANCH_TITLE_CHARS {
            break;
        }
        words.push('-');
        // Only the first word can be longer than all the room there is.
        words.push_str(&word[..word.len().min(BRANCH_TITLE_CHARS)]);
    }
    format!("{key}{words}")
}

/// `word` in lowercase ASCII, without what can't be said in it.
fn plain(word: &str) -> String {
    word.chars()
        .flat_map(char::to_lowercase)
        .filter_map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => Some('a'),
            'é' | 'è' | 'ë' | 'ê' => Some('e'),
            'í' | 'ì' | 'ï' | 'î' => Some('i'),
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => Some('o'),
            'ú' | 'ù' | 'ü' | 'û' => Some('u'),
            'ñ' => Some('n'),
            'ç' => Some('c'),
            c => c.is_ascii_alphanumeric().then_some(c),
        })
        .collect()
}

/// The first issue key of one of `projects` that `text` names, as a branch or a title does:
/// `feature/shop-142-login` names `SHOP-142`.
pub fn issue_key_in(text: &str, projects: &[String]) -> Option<String> {
    let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices('-').find_map(|(dash, _)| {
        let (before, after) = (&text[..dash], &text[dash + 1..]);
        let word = &before[before.trim_end_matches(in_word).len()..];
        let number = &after[..after.len() - after.trim_start_matches(in_word).len()];
        let is_number = !number.is_empty()
            && !number.starts_with('0')
            && number.bytes().all(|byte| byte.is_ascii_digit());
        let project = projects
            .iter()
            .find(|project| is_number && project.eq_ignore_ascii_case(word))?;
        Some(format!("{}-{number}", project.to_uppercase()))
    })
}

#[cfg(test)]
mod tests {
    use super::{issue_branch, issue_key_in};

    #[test]
    fn a_branch_starts_with_the_key_and_stays_short() {
        assert_eq!(
            issue_branch("SHOP-142", "El login entra en bucle: ¡año nuevo!"),
            "SHOP-142-el-login-entra-en-bucle-ano-nuevo"
        );
        assert_eq!(
            issue_branch(
                "SHOP-9",
                "Add a CSV export to the reports page with filters"
            ),
            "SHOP-9-add-a-csv-export-to-the-reports-page"
        );
        assert_eq!(issue_branch("SHOP-9", "修正"), "SHOP-9");
        assert_eq!(
            issue_branch("SHOP-9", &format!("{} fails", "a".repeat(250))),
            format!("SHOP-9-{}", "a".repeat(40))
        );
    }

    #[test]
    fn a_key_is_found_only_for_a_known_project() {
        let projects = ["SHOP".to_owned(), "OPS_2".to_owned()];
        let found = |text: &str| issue_key_in(text, &projects);
        assert_eq!(found("feature/shop-142-login").as_deref(), Some("SHOP-142"));
        assert_eq!(found("OPS_2-7: rotate keys").as_deref(), Some("OPS_2-7"));
        assert_eq!(found("utf-8-and-shop-3").as_deref(), Some("SHOP-3"));
        assert_eq!(found("fix/utf-8"), None);
        assert_eq!(found("workshop-142"), None);
        assert_eq!(found("shop/142"), None);
        assert_eq!(found("shop/1 fix-shop-10").as_deref(), Some("SHOP-10"));
        assert_eq!(found("shop/12-workshop-123"), None);
        assert_eq!(found("año-shop-3").as_deref(), Some("SHOP-3"));
        assert_eq!(found("shop-0142"), None);
        assert_eq!(found("shop"), None);
    }
}
