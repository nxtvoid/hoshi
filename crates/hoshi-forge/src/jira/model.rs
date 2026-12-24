//! What Jira answers, turned into hoshi-core's issues.

use super::adf;
use hoshi_core::{
    Issue, IssueAttachment, IssueComment, IssueDetail, IssueMove, IssueParent, IssuePermissions,
    IssuePerson, IssueStage, IssueStatus,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawUser {
    account_id: String,
    display_name: Option<String>,
}

impl RawUser {
    pub fn name(&self) -> String {
        self.display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.account_id.clone())
    }

    pub fn person(self) -> IssuePerson {
        IssuePerson {
            name: self.name(),
            id: self.account_id,
        }
    }
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStatus {
    name: String,
    status_category: Option<Category>,
}

#[derive(Deserialize)]
struct Category {
    key: String,
}

impl RawStatus {
    fn status(self) -> IssueStatus {
        let stage = match self.status_category.as_ref().map(|each| each.key.as_str()) {
            Some("done") => IssueStage::Done,
            Some("indeterminate") => IssueStage::InProgress,
            _ => IssueStage::ToDo,
        };
        IssueStatus {
            name: self.name,
            stage,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    project_type_key: Option<String>,
}

#[derive(Deserialize)]
struct RawParent {
    key: String,
    fields: Option<ParentFields>,
}

#[derive(Deserialize)]
struct ParentFields {
    summary: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAttachment {
    id: String,
    filename: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct RawTransition {
    id: String,
    name: String,
    to: RawStatus,
}

#[derive(Deserialize)]
pub struct RawIssue {
    key: String,
    fields: Fields,
    #[serde(default)]
    transitions: Vec<RawTransition>,
}

#[derive(Deserialize)]
struct Fields {
    summary: Option<String>,
    status: RawStatus,
    issuetype: Option<Named>,
    priority: Option<Named>,
    project: Option<Project>,
    assignee: Option<RawUser>,
    reporter: Option<RawUser>,
    #[serde(default)]
    updated: String,
    #[serde(default)]
    labels: Option<Vec<String>>,
    parent: Option<RawParent>,
    #[serde(default)]
    attachment: Option<Vec<RawAttachment>>,
    #[serde(default)]
    description: Value,
    #[serde(flatten)]
    others: HashMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComment {
    id: String,
    author: Option<RawUser>,
    #[serde(default)]
    body: Value,
    created: String,
    jsd_public: Option<bool>,
}

/// Newest first.
#[derive(Deserialize)]
pub struct RawComments {
    comments: Vec<RawComment>,
    #[serde(default)]
    total: u32,
}

/// Jira writes `+0000` where RFC 3339 has `+00:00`.
fn moment(text: &str) -> String {
    let zone = text.len().checked_sub(5).and_then(|at| text.get(at..));
    match zone {
        Some(zone)
            if zone.starts_with(['+', '-']) && zone[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("{}:{}", &text[..text.len() - 2], &text[text.len() - 2..])
        }
        _ => text.to_owned(),
    }
}

/// The sprint it is in, or else the last one it was: an active one, a future one, then any.
fn sprint(value: &Value) -> Option<String> {
    let sprints = value.as_array()?;
    let in_state = |state: &str| sprints.iter().find(|sprint| sprint["state"] == state);
    in_state("active")
        .or_else(|| in_state("future"))
        .or(sprints.last())?["name"]
        .as_str()
        .map(str::to_owned)
}

impl RawIssue {
    /// A comment on it can reach the customer who opened it.
    pub fn has_customer(&self) -> bool {
        self.fields
            .project
            .as_ref()
            .and_then(|project| project.project_type_key.as_deref())
            == Some("service_desk")
    }

    pub fn issue(self, site: &str) -> Issue {
        Issue {
            url: format!("https://{site}/browse/{}", self.key),
            key: self.key,
            title: self.fields.summary.unwrap_or_default(),
            status: self.fields.status.status(),
            kind: self.fields.issuetype.map(|kind| kind.name),
            priority: self.fields.priority.map(|priority| priority.name),
            assignee: self.fields.assignee.map(|user| user.name()),
            updated_at: moment(&self.fields.updated),
        }
    }

    pub fn detail(
        mut self,
        site: &str,
        comments: RawComments,
        sprint_field: Option<&str>,
        allowed: IssuePermissions,
    ) -> IssueDetail {
        let has_customer = self.has_customer();
        let fields = &mut self.fields;
        let description = fields.description.take();
        let reporter = fields.reporter.take().map(|user| user.name());
        let labels = fields.labels.take().unwrap_or_default();
        let sprint = sprint_field
            .and_then(|id| fields.others.get(id))
            .and_then(sprint);
        let parent = fields.parent.take().map(|parent| IssueParent {
            title: parent
                .fields
                .and_then(|fields| fields.summary)
                .unwrap_or_default(),
            key: parent.key,
        });
        let attachments = fields
            .attachment
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|each| IssueAttachment {
                id: each.id,
                name: each.filename,
                mime_type: each.mime_type,
                bytes: each.size,
            })
            .collect();
        let moves = std::mem::take(&mut self.transitions)
            .into_iter()
            .map(|each| IssueMove {
                id: each.id,
                name: each.name,
                to: each.to.status(),
            })
            .collect();
        let older_comments = comments
            .total
            .saturating_sub(comments.comments.len() as u32);
        let comments = comments
            .comments
            .into_iter()
            .rev()
            .map(|comment| IssueComment {
                id: comment.id,
                author: comment.author.map(|user| user.name()),
                body: adf::to_markdown(&comment.body),
                created_at: moment(&comment.created),
                internal: has_customer && comment.jsd_public == Some(false),
            })
            .collect();
        IssueDetail {
            description: adf::to_markdown(&description),
            description_locked: adf::is_lossy(&description),
            reporter,
            labels,
            sprint,
            parent,
            moves,
            attachments,
            comments,
            older_comments,
            has_customer,
            allowed,
            issue: self.issue(site),
        }
    }
}
