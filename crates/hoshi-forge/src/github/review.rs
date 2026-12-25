//! Comments on lines of the diff and the review that groups them. GitHub keeps one pending
//! review per person and pull request, and takes no other comment on a line meanwhile.

use super::GitHub;
use crate::{ForgeError, RepositoryRef};
use hoshi_core::{DiffPlace, DiffSide, PullRequestAction, ReviewVerdict};
use serde::Deserialize;
use serde_json::{Value, json};

const PENDING_REVIEW_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviews(first: 1, states: [PENDING]) { nodes {
        id body comments(first: 100) { totalCount nodes { id } }
      } }
    }
  }
}";
const ADD_REVIEW: &str = "
mutation($input: AddPullRequestReviewInput!) {
  addPullRequestReview(input: $input) { pullRequestReview { id } }
}";
const ADD_THREAD: &str = "
mutation($input: AddPullRequestReviewThreadInput!) {
  addPullRequestReviewThread(input: $input) { thread { id } }
}";
const ADD_REPLY: &str = "
mutation($input: AddPullRequestReviewThreadReplyInput!) {
  addPullRequestReviewThreadReply(input: $input) { clientMutationId }
}";
const SUBMIT_REVIEW: &str = "
mutation($input: SubmitPullRequestReviewInput!) {
  submitPullRequestReview(input: $input) { clientMutationId }
}";
const DELETE_REVIEW: &str = "
mutation($input: DeletePullRequestReviewInput!) {
  deletePullRequestReview(input: $input) { clientMutationId }
}";

#[derive(Deserialize)]
struct PendingData {
    repository: Option<PendingRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingRepository {
    pull_request: Option<PendingPullRequest>,
}

#[derive(Deserialize)]
struct PendingPullRequest {
    reviews: PendingReviews,
}

#[derive(Deserialize)]
struct PendingReviews {
    nodes: Vec<PendingReview>,
}

#[derive(Deserialize)]
struct PendingReview {
    id: String,
    /// What another client wrote for the whole review.
    #[serde(default)]
    body: String,
    comments: PendingComments,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingComments {
    total_count: u32,
    #[serde(default)]
    nodes: Vec<Id>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddedReview {
    add_pull_request_review: Option<Added>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Added {
    pull_request_review: Option<Id>,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

impl GitHub {
    /// Carries out `action` when it is part of a review; `None` when it isn't.
    pub(super) fn review(
        &self,
        repository: &RepositoryRef,
        number: u32,
        forge_id: &str,
        action: &PullRequestAction,
    ) -> Option<Result<(), ForgeError>> {
        let pending = || self.pending_review(repository, number);
        // Adds to the pending review, or to a new one that goes again if it stays empty.
        let add = |mutation: &str, mut input: Value| {
            let (review, started) = match pending()? {
                Some(review) => (review.id, false),
                None => (self.start_review(forge_id)?, true),
            };
            input["pullRequestReviewId"] = json!(review);
            let added = self.mutate(mutation, json!({ "input": input }));
            if added.is_err()
                && started
                && let Err(error) = self.drop_empty(pending())
            {
                eprintln!("hoshi: an empty review stays on GitHub: {error}");
            }
            added
        };
        Some(match action {
            PullRequestAction::CommentOnLine {
                place,
                body,
                pending: true,
            } => add(ADD_THREAD, thread_at(place, body)),
            PullRequestAction::CommentOnLine {
                place,
                body,
                pending: false,
            } => self.drop_empty(pending()).and_then(|dropped| {
                if !dropped {
                    return Err(ForgeError::Conflict(
                        "you have a pending review here: add the comment to it, or send it first"
                            .into(),
                    ));
                }
                let review = json!({
                    "pullRequestId": forge_id,
                    "event": "COMMENT",
                    "threads": [thread_at(place, body)],
                });
                self.mutate(ADD_REVIEW, json!({ "input": review }))
            }),
            PullRequestAction::DraftReply { thread_id, body } => add(
                ADD_REPLY,
                json!({ "pullRequestReviewThreadId": thread_id, "body": body }),
            ),
            PullRequestAction::SubmitReview { verdict, body } => pending().and_then(|review| {
                let mut input = json!({ "event": event(*verdict) });
                if !body.trim().is_empty() {
                    input["body"] = json!(body);
                }
                let (mutation, key, id) = match &review {
                    Some(review) => (SUBMIT_REVIEW, "pullRequestReviewId", review.id.as_str()),
                    None => (ADD_REVIEW, "pullRequestId", forge_id),
                };
                input[key] = json!(id);
                self.mutate(mutation, json!({ "input": input }))
            }),
            PullRequestAction::DiscardReview { comments } => {
                pending().and_then(|review| match review {
                    Some(review) if !review.body.trim().is_empty() => Err(ForgeError::Conflict(
                        "the review has a summary written on GitHub: discard it there".into(),
                    )),
                    Some(review)
                        if review.comments.total_count as usize > review.comments.nodes.len()
                            || review
                                .comments
                                .nodes
                                .iter()
                                .any(|each| !comments.contains(&each.id)) =>
                    {
                        Err(ForgeError::Conflict(
                            "the review has comments written since: look at it again".into(),
                        ))
                    }
                    Some(review) => self.delete_review(&review.id),
                    None => Ok(()),
                })
            }
            _ => return None,
        })
    }

    fn pending_review(
        &self,
        repository: &RepositoryRef,
        number: u32,
    ) -> Result<Option<PendingReview>, ForgeError> {
        let variables = json!({
            "owner": repository.owner,
            "name": repository.name,
            "number": number,
        });
        let data: PendingData = self.graphql(PENDING_REVIEW_QUERY, variables)?;
        let pull_request = data
            .repository
            .and_then(|repository| repository.pull_request)
            .ok_or(ForgeError::NotFound)?;
        Ok(pull_request.reviews.nodes.into_iter().next())
    }

    fn start_review(&self, forge_id: &str) -> Result<String, ForgeError> {
        let variables = json!({ "input": { "pullRequestId": forge_id } });
        let added: AddedReview = self.graphql(ADD_REVIEW, variables)?;
        added
            .add_pull_request_review
            .and_then(|added| added.pull_request_review)
            .map(|review| review.id)
            .ok_or_else(|| ForgeError::Unexpected("GitHub started no review".into()))
    }

    /// Deletes a review with nothing in it, which would still stop comments made at once;
    /// whether none is left.
    fn drop_empty(
        &self,
        pending: Result<Option<PendingReview>, ForgeError>,
    ) -> Result<bool, ForgeError> {
        match pending? {
            Some(review) if review.comments.total_count == 0 && review.body.trim().is_empty() => {
                self.delete_review(&review.id).map(|()| true)
            }
            left => Ok(left.is_none()),
        }
    }

    fn delete_review(&self, id: &str) -> Result<(), ForgeError> {
        self.mutate(
            DELETE_REVIEW,
            json!({ "input": { "pullRequestReviewId": id } }),
        )
    }
}

fn thread_at(place: &DiffPlace, body: &str) -> Value {
    let side = match place.side {
        DiffSide::Old => "LEFT",
        DiffSide::New => "RIGHT",
    };
    json!({ "path": place.path, "line": place.line, "side": side, "body": body })
}

fn event(verdict: ReviewVerdict) -> &'static str {
    match verdict {
        ReviewVerdict::Comment => "COMMENT",
        ReviewVerdict::Approve => "APPROVE",
        ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Forge;
    use crate::fake::{FakeApi, repository};

    const ASK_PENDING: &str = "POST /graphql states: [PENDING]";
    const DONE: (u16, &str) = (200, r#"{"data":{}}"#);

    fn none_pending() -> String {
        r#"{"data":{"repository":{"pullRequest":{"reviews":{"nodes":[]}}}}}"#.into()
    }

    fn pending_with(comments: u32) -> String {
        json!({ "data": { "repository": { "pullRequest": { "reviews": { "nodes": [
            { "id": "PRR_1", "body": "", "comments": {
                "totalCount": comments,
                "nodes": (1..=comments).map(|id| json!({ "id": id.to_string() })).collect::<Vec<_>>(),
            } }
        ] } } } } })
        .to_string()
    }

    fn discard(comments: &[&str]) -> PullRequestAction {
        PullRequestAction::DiscardReview {
            comments: comments.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    fn comment(pending: bool) -> PullRequestAction {
        PullRequestAction::CommentOnLine {
            place: DiffPlace {
                path: "src/a.rs".into(),
                line: 4,
                side: DiffSide::Old,
            },
            body: "Why?".into(),
            pending,
        }
    }

    /// The inputs of the mutations `action` sends when `pending` is what GitHub has.
    fn sent(pending: &str, action: &PullRequestAction) -> (Result<(), ForgeError>, Vec<Value>) {
        let started = r#"{"data":{"addPullRequestReview":{"pullRequestReview":{"id":"PRR_2"}}}}"#;
        let api = FakeApi::start([
            (ASK_PENDING, 200, pending),
            ("POST /graphql addPullRequestReview(", 200, started),
            ("POST /graphql addPullRequestReviewThread(", DONE.0, DONE.1),
            ("POST /graphql submitPullRequestReview(", DONE.0, DONE.1),
            ("POST /graphql deletePullRequestReview(", DONE.0, DONE.1),
        ]);
        let done = api.github().act(&repository(), 3, "PR_1", action);
        let inputs = api
            .requests()
            .iter()
            .filter_map(|(_, body)| {
                let body: Value = serde_json::from_str(body).unwrap();
                body["variables"].get("input").cloned()
            })
            .collect();
        (done, inputs)
    }

    #[test]
    fn the_first_pending_comment_starts_the_review_and_the_next_joins_it() {
        let (done, inputs) = sent(&none_pending(), &comment(true));
        assert_eq!(done, Ok(()));
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0], json!({ "pullRequestId": "PR_1" }));
        assert_eq!(inputs[1]["pullRequestReviewId"], "PRR_2");
        assert_eq!(inputs[1]["side"], "LEFT");

        let (_, inputs) = sent(&pending_with(1), &comment(true));
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["pullRequestReviewId"], "PRR_1");
    }

    #[test]
    fn a_comment_at_once_is_a_review_of_its_own() {
        let (done, inputs) = sent(&none_pending(), &comment(false));
        assert_eq!(done, Ok(()));
        assert_eq!(inputs[0]["event"], "COMMENT");
        assert_eq!(inputs[0]["threads"][0]["line"], 4);

        let (done, inputs) = sent(&pending_with(0), &comment(false));
        assert_eq!(done, Ok(()));
        assert_eq!(inputs[0], json!({ "pullRequestReviewId": "PRR_1" }));
        assert_eq!(inputs.len(), 2);

        let (done, inputs) = sent(&pending_with(2), &comment(false));
        assert!(matches!(done, Err(ForgeError::Conflict(_))));
        assert!(inputs.is_empty(), "a review with comments is never deleted");
    }

    #[test]
    fn a_pending_reply_that_fails_leaves_no_empty_review() {
        let reply = PullRequestAction::DraftReply {
            thread_id: "PRRT_1".into(),
            body: "Done".into(),
        };
        let started = r#"{"data":{"addPullRequestReview":{"pullRequestReview":{"id":"PRR_1"}}}}"#;
        let api = FakeApi::start([
            (ASK_PENDING, 200, pending_with(0).as_str()),
            ("POST /graphql addPullRequestReview(", 200, started),
            ("POST /graphql deletePullRequestReview(", DONE.0, DONE.1),
        ]);
        let github = api.github();
        let act = || github.act(&repository(), 3, "PR_1", &reply);
        let deleted = || {
            let requests = api.requests();
            let deletions = requests
                .iter()
                .filter(|(_, body)| body.contains("deletePullRequestReview("));
            deletions.count()
        };
        api.answer_once(ASK_PENDING, 200, &none_pending());
        assert!(act().is_err());
        assert_eq!(deleted(), 1);
        api.answer(ASK_PENDING, 200, &pending_with(1));
        assert!(act().is_err());
        assert_eq!(deleted(), 1, "one that was there stays");

        api.answer(
            "POST /graphql addPullRequestReviewThreadReply(",
            DONE.0,
            DONE.1,
        );
        assert_eq!(act(), Ok(()));
        let (_, body) = api.requests().pop().unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["variables"]["input"],
            json!({
                "pullRequestReviewId": "PRR_1", "pullRequestReviewThreadId": "PRRT_1",
                "body": "Done"
            })
        );
    }

    #[test]
    fn submitting_sends_the_pending_review_or_a_new_one() {
        let submit = PullRequestAction::SubmitReview {
            verdict: ReviewVerdict::RequestChanges,
            body: "See below".into(),
        };
        let (_, inputs) = sent(&pending_with(2), &submit);
        assert_eq!(
            inputs,
            [json!({
                "event": "REQUEST_CHANGES", "body": "See below", "pullRequestReviewId": "PRR_1"
            })]
        );
        let (_, inputs) = sent(&none_pending(), &submit);
        assert_eq!(inputs[0]["pullRequestId"], "PR_1");
    }

    #[test]
    fn discarding_deletes_the_pending_review_the_user_saw() {
        let (done, inputs) = sent(&pending_with(2), &discard(&["1", "2"]));
        assert_eq!(done, Ok(()));
        assert_eq!(inputs, [json!({ "pullRequestReviewId": "PRR_1" })]);
        let (done, inputs) = sent(&pending_with(2), &discard(&["1"]));
        assert!(matches!(done, Err(ForgeError::Conflict(_))));
        assert!(inputs.is_empty());
    }

    #[test]
    fn a_review_with_only_its_own_words_is_not_an_empty_one() {
        let mut written: Value = serde_json::from_str(&pending_with(0)).unwrap();
        written["data"]["repository"]["pullRequest"]["reviews"]["nodes"][0]["body"] =
            json!("Summary");
        let written = written.to_string();
        for action in [comment(false), discard(&[])] {
            let (done, inputs) = sent(&written, &action);
            assert!(matches!(done, Err(ForgeError::Conflict(_))));
            assert!(inputs.is_empty());
        }
    }
}
