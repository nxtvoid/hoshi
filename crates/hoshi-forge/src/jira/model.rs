//! What Jira answers, turned into hoshi-core's issues.

use super::adf;
use hoshi_core::{
    Issue, IssueAttachment, IssueComment, IssueDetail, IssueMove, IssueParent, IssuePermissions,
    IssuePerson, IssueStage, IssueStatus, Subtask,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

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

/// A kind of issue a project has.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawKind {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Its name in English, whatever language the site is in.
    untranslated_name: Option<String>,
    #[serde(default)]
    subtask: bool,
    hierarchy_level: Option<i32>,
}

impl RawKind {
    pub fn level(&self) -> i32 {
        self.hierarchy_level
            .unwrap_or(if self.subtask { -1 } else { 0 })
    }

    fn is_untranslated(&self, name: &str) -> bool {
        self.untranslated_name
            .as_ref()
            .is_some_and(|own| own.eq_ignore_ascii_case(name))
    }

    fn is_standard(&self, asked: Standard) -> bool {
        asked == Standard::Subtask && self.subtask
            || [Some(&self.name), self.untranslated_name.as_ref()]
                .into_iter()
                .flatten()
                .any(|name| Standard::named(name) == Some(asked))
    }

    /// The one called `name` on the site, or else in English, or else by another of its usual
    /// names: a site in Spanish can still call its subtasks `Subtask`.
    pub fn named<'a>(kinds: &'a [Self], name: &str) -> Option<&'a Self> {
        kinds
            .iter()
            .find(|kind| kind.name.to_lowercase() == name.to_lowercase())
            .or_else(|| kinds.iter().find(|kind| kind.is_untranslated(name)))
            .or_else(|| {
                let asked = Standard::named(name)?;
                kinds.iter().find(|kind| kind.is_standard(asked))
            })
    }

    /// The one to create at `level` when nobody says which: a task, or else the first.
    pub fn usual_at(kinds: &[Self], level: i32) -> Option<&Self> {
        let at_level = || kinds.iter().filter(|kind| kind.level() == level);
        at_level()
            .find(|kind| kind.is_untranslated("Task"))
            .or_else(|| at_level().next())
    }
}

/// The kinds Jira's own templates bring.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standard {
    Epic,
    Story,
    Task,
    Bug,
    Subtask,
}

impl Standard {
    /// By its name in a language hoshi speaks, however it is spaced or hyphenated.
    fn named(name: &str) -> Option<Self> {
        let plain: String = name
            .to_lowercase()
            .chars()
            .filter(|each| each.is_alphanumeric())
            .collect();
        Some(match plain.as_str() {
            "epic" | "épica" | "epica" => Self::Epic,
            "story" | "userstory" | "historia" | "historiadeusuario" => Self::Story,
            "task" | "tarea" => Self::Task,
            "bug" | "error" => Self::Bug,
            "subtask" | "subtarea" => Self::Subtask,
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueKind {
    name: String,
    avatar_id: Option<u64>,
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
struct RawSubtask {
    id: String,
    key: String,
    fields: SubtaskFields,
}

#[derive(Deserialize)]
struct SubtaskFields {
    summary: Option<String>,
    status: RawStatus,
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
    issuetype: Option<IssueKind>,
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
    subtasks: Option<Vec<RawSubtask>>,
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
    parent_id: Option<u64>,
}

/// Newest first.
#[derive(Deserialize)]
pub struct RawComments {
    comments: Vec<RawComment>,
    #[serde(default)]
    total: u32,
}

impl RawComments {
    pub fn len(&self) -> usize {
        self.comments.len()
    }

    pub fn oldest(&self) -> Option<&str> {
        self.comments.last().map(|comment| comment.id.as_str())
    }

    pub fn has_any(&self, ids: &[String]) -> bool {
        self.comments
            .iter()
            .any(|comment| ids.contains(&comment.id))
    }

    /// Takes in the page after it, without what a comment made meanwhile pushed there again.
    /// That comment isn't among these, so it counts as one left to read.
    pub fn extend(&mut self, page: Self) {
        self.total = page.total;
        for comment in page.comments {
            if !self.comments.iter().any(|known| known.id == comment.id) {
                self.comments.push(comment);
            }
        }
    }

    pub fn older(&self) -> u32 {
        self.total.saturating_sub(self.comments.len() as u32)
    }

    /// Oldest first. `me` is the signed-in account's id.
    pub fn read(self, has_customer: bool, me: Option<&str>) -> Vec<IssueComment> {
        self.comments
            .into_iter()
            .rev()
            .map(|comment| IssueComment {
                id: comment.id,
                reply_to: comment.parent_id.map(|id| id.to_string()),
                mine: me.is_some()
                    && comment.author.as_ref().map(|user| user.account_id.as_str()) == me,
                locked: adf::is_lossy(&comment.body),
                author: comment.author.map(|user| user.name()),
                body: adf::to_markdown(&comment.body),
                created_at: moment(&comment.created),
                internal: has_customer && comment.jsd_public == Some(false),
            })
            .collect()
    }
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

/// Attachments asked at once for what texts call them.
const ASKED_AT_ONCE: usize = 8;

impl RawIssue {
    /// Gives the pictures of its texts the names of their files, which Jira often leaves out.
    /// `media_id` tells what the texts call an attachment, and is only asked when one is.
    pub fn name_pictures(
        &mut self,
        comments: &mut RawComments,
        media_id: impl Fn(&str) -> Option<String> + Sync,
    ) {
        let Some(attachments) = &self.fields.attachment else {
            return;
        };
        let is_file = |name: &str| attachments.iter().any(|each| each.filename == name);
        let mut nameless = HashSet::new();
        let texts = || comments.comments.iter().map(|comment| &comment.body);
        for text in texts().chain([&self.fields.description]) {
            adf::nameless_media(text, &is_file, &mut nameless);
        }
        let mut names = HashMap::new();
        for some in attachments.chunks(ASKED_AT_ONCE) {
            if nameless.iter().all(|id| names.contains_key(id)) {
                break;
            }
            let found = std::thread::scope(|scope| {
                let asked: Vec<_> = some
                    .iter()
                    .map(|each| scope.spawn(|| Some((media_id(&each.id)?, each.filename.clone()))))
                    .collect();
                asked
                    .into_iter()
                    .filter_map(|each| each.join().ok()?)
                    .collect::<Vec<_>>()
            });
            names.extend(found);
        }
        names.retain(|id, _| nameless.contains(id));
        if names.is_empty() {
            return;
        }
        adf::name_media(&mut self.fields.description, &names);
        for comment in &mut comments.comments {
            adf::name_media(&mut comment.body, &names);
        }
    }

    pub fn subtask_ids(&self) -> Vec<&str> {
        let subtasks = self.fields.subtasks.iter().flatten();
        subtasks.map(|each| each.id.as_str()).collect()
    }

    /// Puts its subtasks in the order of `keys`, and those it lacks last.
    pub fn order_subtasks(&mut self, keys: &[String]) {
        self.fields.subtasks.iter_mut().for_each(|subtasks| {
            subtasks.sort_by_key(|each| {
                let at = keys.iter().position(|key| *key == each.key);
                at.unwrap_or(keys.len())
            })
        });
    }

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
            kind_icon: self
                .fields
                .issuetype
                .as_ref()
                .and_then(|kind| kind.avatar_id)
                .map(|id| id.to_string()),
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
        me: Option<&str>,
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
            .filter(|each| each.to.name != self.fields.status.name)
            .map(|each| IssueMove {
                id: each.id,
                name: each.name,
                to: each.to.status(),
            })
            .collect();
        let subtasks = self
            .fields
            .subtasks
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|each| Subtask {
                key: each.key,
                title: each.fields.summary.unwrap_or_default(),
                status: each.fields.status.status(),
            })
            .collect();
        let older_comments = comments.older();
        IssueDetail {
            description: adf::to_markdown(&description),
            description_locked: adf::is_lossy(&description),
            reporter,
            labels,
            sprint,
            parent,
            subtasks,
            subtasks_unranked: false,
            moves,
            attachments,
            comments: comments.read(has_customer, me),
            older_comments,
            has_customer,
            allowed,
            issue: self.issue(site),
        }
    }
}
