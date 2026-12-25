//! What each pull request change is on Bitbucket Cloud's REST API.

use super::Method;
use hoshi_core::{DiffSide, MergeMethod, PullRequestAction, ReviewVerdict};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// One request under the pull request's own path (`""` is the pull request itself).
    Request {
        method: Method,
        path: String,
        body: Option<Value>,
    },
    /// The strategy depends on what the destination branch allows, read first.
    Merge(MergeMethod),
    /// Bitbucket replaces the whole reviewer list, so the current one is read first.
    Reviewers {
        /// UUIDs.
        add: Vec<String>,
        /// Logins.
        remove: Vec<String>,
    },
    /// Bitbucket's API keeps pending comments but can't publish them, so each is posted
    /// again and its pending copy deleted.
    SubmitReview {
        verdict: ReviewVerdict,
        body: String,
    },
    DiscardReview {
        comments: Vec<String>,
    },
    /// The forge has no way to do it.
    Unsupported(&'static str),
}

fn request(method: Method, path: impl Into<String>, body: Option<Value>) -> Plan {
    Plan::Request {
        method,
        path: path.into(),
        body,
    }
}

pub fn plan(action: &PullRequestAction) -> Plan {
    match action {
        PullRequestAction::Merge { method } => Plan::Merge(*method),
        PullRequestAction::SetOpen { open: false } => request(Method::Post, "/decline", None),
        PullRequestAction::SetOpen { open: true } => {
            Plan::Unsupported("Bitbucket can't reopen a declined pull request")
        }
        PullRequestAction::SetDraft { .. } => {
            Plan::Unsupported("Bitbucket's API can't change a pull request's draft state")
        }
        PullRequestAction::Edit { title, body } => {
            let mut edited = json!({ "title": title });
            if let Some(body) = body {
                edited["description"] = json!(body);
            }
            request(Method::Put, "", Some(edited))
        }
        PullRequestAction::RequestReviewers { ids } => Plan::Reviewers {
            add: ids.clone(),
            remove: Vec::new(),
        },
        PullRequestAction::RemoveReviewers { names } => Plan::Reviewers {
            add: Vec::new(),
            remove: names.clone(),
        },
        PullRequestAction::AddLabels { .. } | PullRequestAction::RemoveLabel { .. } => {
            Plan::Unsupported("Bitbucket pull requests have no labels")
        }
        PullRequestAction::Comment { body } => request(
            Method::Post,
            "/comments",
            Some(json!({ "content": { "raw": body } })),
        ),
        PullRequestAction::ReplyToThread { thread_id, body } => match thread_id.parse::<u64>() {
            Ok(parent) => request(
                Method::Post,
                "/comments",
                Some(json!({ "content": { "raw": body }, "parent": { "id": parent } })),
            ),
            Err(_) => Plan::Unsupported("not a Bitbucket comment"),
        },
        PullRequestAction::DraftReply { thread_id, body } => match id(thread_id) {
            Some(parent) => request(
                Method::Post,
                "/comments",
                Some(json!({
                    "content": { "raw": body },
                    "parent": { "id": parent },
                    "pending": true,
                })),
            ),
            None => Plan::Unsupported("not a Bitbucket comment"),
        },
        PullRequestAction::CommentOnLine {
            place,
            body,
            pending,
        } => {
            let side = match place.side {
                DiffSide::Old => "from",
                DiffSide::New => "to",
            };
            let mut comment = json!({
                "content": { "raw": body },
                "inline": { "path": place.path, side: place.line },
            });
            if *pending {
                comment["pending"] = json!(true);
            }
            request(Method::Post, "/comments", Some(comment))
        }
        PullRequestAction::SubmitReview { verdict, body } => Plan::SubmitReview {
            verdict: *verdict,
            body: body.clone(),
        },
        PullRequestAction::DiscardReview { comments } => Plan::DiscardReview {
            comments: comments.clone(),
        },
        PullRequestAction::SetThreadResolved {
            thread_id,
            resolved,
        } => match thread_id.parse::<u64>() {
            Ok(id) => request(
                if *resolved {
                    Method::Post
                } else {
                    Method::Delete
                },
                format!("/comments/{id}/resolve"),
                None,
            ),
            Err(_) => Plan::Unsupported("not a Bitbucket comment"),
        },
        PullRequestAction::EditComment { comment_id, body } => match id(comment_id) {
            Some(id) => request(
                Method::Put,
                format!("/comments/{id}"),
                Some(json!({ "content": { "raw": body } })),
            ),
            None => Plan::Unsupported("not a Bitbucket comment"),
        },
        PullRequestAction::DeleteComment { comment_id } => match id(comment_id) {
            Some(id) => request(Method::Delete, format!("/comments/{id}"), None),
            None => Plan::Unsupported("not a Bitbucket comment"),
        },
        PullRequestAction::CreateTask { body, comment_id } => {
            let mut task = json!({ "content": { "raw": body } });
            if let Some(comment) = comment_id.as_deref() {
                let Some(comment) = id(comment) else {
                    return Plan::Unsupported("not a Bitbucket comment");
                };
                task["comment"] = json!({ "id": comment });
            }
            request(Method::Post, "/tasks", Some(task))
        }
        PullRequestAction::SetTaskResolved { task_id, resolved } => match id(task_id) {
            Some(id) => request(
                Method::Put,
                format!("/tasks/{id}"),
                Some(json!({ "state": if *resolved { "RESOLVED" } else { "UNRESOLVED" } })),
            ),
            None => Plan::Unsupported("not a Bitbucket task"),
        },
        PullRequestAction::DeleteTask { task_id } => match id(task_id) {
            Some(id) => request(Method::Delete, format!("/tasks/{id}"), None),
            None => Plan::Unsupported("not a Bitbucket task"),
        },
        PullRequestAction::SetApproved { approved } => request(
            if *approved {
                Method::Post
            } else {
                Method::Delete
            },
            "/approve",
            None,
        ),
        PullRequestAction::SetChangesRequested { requested } => request(
            if *requested {
                Method::Post
            } else {
                Method::Delete
            },
            "/request-changes",
            None,
        ),
    }
}

fn id(text: &str) -> Option<u64> {
    text.parse().ok()
}

/// The reviewer list to send: the current one, plus the added, minus the removed, by UUID.
pub fn reviewer_list(current: &[String], add: &[String], remove: &[String]) -> Value {
    let mut uuids: Vec<&String> = current
        .iter()
        .filter(|uuid| !remove.contains(uuid))
        .collect();
    for uuid in add {
        if !uuids.contains(&uuid) {
            uuids.push(uuid);
        }
    }
    json!({ "reviewers": uuids.iter().map(|uuid| json!({ "uuid": uuid })).collect::<Vec<_>>() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_hang_under_their_comment_and_resolve_by_state() {
        assert_eq!(
            plan(&PullRequestAction::CreateTask {
                body: "add a test".into(),
                comment_id: Some("41".into()),
            }),
            request(
                Method::Post,
                "/tasks",
                Some(json!({ "content": { "raw": "add a test" }, "comment": { "id": 41 } }))
            )
        );
        assert_eq!(
            plan(&PullRequestAction::CreateTask {
                body: "add a test".into(),
                comment_id: None,
            }),
            request(
                Method::Post,
                "/tasks",
                Some(json!({ "content": { "raw": "add a test" } }))
            )
        );
        assert_eq!(
            plan(&PullRequestAction::SetTaskResolved {
                task_id: "7".into(),
                resolved: true,
            }),
            request(
                Method::Put,
                "/tasks/7",
                Some(json!({ "state": "RESOLVED" }))
            )
        );
    }

    #[test]
    fn votes_are_taken_back_with_delete() {
        assert_eq!(
            plan(&PullRequestAction::SetApproved { approved: false }),
            request(Method::Delete, "/approve", None)
        );
        assert_eq!(
            plan(&PullRequestAction::SetChangesRequested { requested: true }),
            request(Method::Post, "/request-changes", None)
        );
        assert_eq!(
            plan(&PullRequestAction::Merge {
                method: MergeMethod::Squash
            }),
            Plan::Merge(MergeMethod::Squash)
        );
    }

    #[test]
    fn a_new_title_leaves_the_description_alone() {
        let edit = |body: Option<&str>| {
            plan(&PullRequestAction::Edit {
                title: "New".into(),
                body: body.map(str::to_owned),
            })
        };
        assert_eq!(
            edit(None),
            request(Method::Put, "", Some(json!({ "title": "New" })))
        );
        assert_eq!(
            edit(Some("Text")),
            request(
                Method::Put,
                "",
                Some(json!({ "title": "New", "description": "Text" }))
            )
        );
    }

    #[test]
    fn comments_are_edited_and_deleted_by_id() {
        assert_eq!(
            plan(&PullRequestAction::EditComment {
                comment_id: "41".into(),
                body: "better".into(),
            }),
            request(
                Method::Put,
                "/comments/41",
                Some(json!({ "content": { "raw": "better" } }))
            )
        );
        assert!(matches!(
            plan(&PullRequestAction::DeleteComment {
                comment_id: "PRRC_x".into(),
            }),
            Plan::Unsupported(_)
        ));
    }

    #[test]
    fn replies_and_resolves_by_comment_id() {
        assert_eq!(
            plan(&PullRequestAction::ReplyToThread {
                thread_id: "41".into(),
                body: "ok".into()
            }),
            request(
                Method::Post,
                "/comments",
                Some(json!({ "content": { "raw": "ok" }, "parent": { "id": 41 } }))
            )
        );
        assert_eq!(
            plan(&PullRequestAction::SetThreadResolved {
                thread_id: "41".into(),
                resolved: false
            }),
            request(Method::Delete, "/comments/41/resolve", None)
        );
    }

    #[test]
    fn refuses_what_bitbucket_lacks() {
        for action in [
            PullRequestAction::SetOpen { open: true },
            PullRequestAction::SetDraft { draft: true },
            PullRequestAction::RemoveLabel { name: "bug".into() },
        ] {
            assert!(matches!(plan(&action), Plan::Unsupported(_)), "{action:?}");
        }
    }

    #[test]
    fn keeps_the_reviewer_list_whole() {
        let current = ["{a}".to_owned(), "{b}".to_owned()];
        assert_eq!(
            reviewer_list(&current, &["{c}".into(), "{a}".into()], &["{b}".into()]),
            json!({ "reviewers": [{ "uuid": "{a}" }, { "uuid": "{c}" }] })
        );
    }
}
