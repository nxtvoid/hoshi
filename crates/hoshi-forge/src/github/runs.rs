//! The Actions runs of a commit. A run creates its checks in stages: none while it waits for
//! its concurrency group, and those of a job only once the jobs it needs end. Until the run
//! itself ends, every check that exists can have passed with more to come.

use hoshi_core::timestamp_millis;
use serde::Deserialize;
use std::time::{SystemTime, UNIX_EPOCH};

/// GitHub leaves some runs unfinished forever, with nothing left to run. A waiting run waits
/// for another's job, which GitHub's runners end within six hours, so one that hasn't
/// changed for longer is taken for one of those.
const STUCK_AFTER_MILLIS: i64 = 6 * 60 * 60 * 1000;

#[derive(Deserialize)]
pub(super) struct Suites {
    nodes: Option<Vec<Option<Suite>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Suite {
    status: String,
    updated_at: String,
    /// `None` when the account can't read the repository's runs.
    workflow_run: Option<Run>,
}

#[derive(Deserialize)]
struct Run {
    url: String,
    workflow: Workflow,
}

#[derive(Deserialize)]
struct Workflow {
    name: String,
}

impl Suite {
    pub fn name(&self) -> &str {
        self.workflow_run
            .as_ref()
            .map_or("GitHub Actions", |run| &run.workflow.name)
    }

    pub fn url(&self) -> Option<&str> {
        self.workflow_run.as_ref().map(|run| run.url.as_str())
    }
}

/// The suites of the runs that can still add checks.
pub(super) fn unfinished(suites: Option<&Suites>, now_millis: i64) -> impl Iterator<Item = &Suite> {
    suites
        .and_then(|suites| suites.nodes.as_ref())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|suite| suite.status != "COMPLETED")
        .filter(move |suite| {
            timestamp_millis(&suite.updated_at)
                .is_some_and(|updated| now_millis - updated < STUCK_AFTER_MILLIS)
        })
}

pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ForgeError;
    use crate::github::{
        NumberData, PULL_REQUEST_BY_NUMBER_QUERY, PULL_REQUEST_QUERY, detail, parse_graphql,
        pull_request_by_number,
    };
    use hoshi_core::{ChecksState, PullRequestCheck};
    use serde_json::{Value, json};

    const NOW: &str = "2026-12-26T17:26:30Z";

    type Read = (Option<ChecksState>, Vec<PullRequestCheck>);

    /// The same commit as the summary and the detail read it at `now`.
    fn read(contexts: &[Value], suites: &[Value], now: &str) -> Read {
        answered(contexts, json!({ "nodes": suites }), json!([]), now).unwrap()
    }

    /// [`read`] of an answer with these `checkSuites` and `errors`.
    fn answered(
        contexts: &[Value],
        suites: Value,
        errors: Value,
        now: &str,
    ) -> Result<Read, ForgeError> {
        let now = timestamp_millis(now).unwrap();
        let pending = |context: &Value| {
            context["status"]
                .as_str()
                .is_some_and(|status| status != "COMPLETED")
        };
        let rollup = match contexts {
            [] => Value::Null,
            _ => json!({
                "state": if contexts.iter().any(|context| context["conclusion"] == "FAILURE") {
                    "FAILURE"
                } else if contexts.iter().any(pending) {
                    "PENDING"
                } else {
                    "SUCCESS"
                },
                "contexts": { "nodes": contexts },
            }),
        };
        let commits = json!({ "nodes": [{ "commit": {
            "statusCheckRollup": rollup,
            "checkSuites": suites,
        } }] });
        let summary = json!({ "errors": errors, "data": { "repository": { "pullRequest": {
            "number": 7, "title": "Fix login", "url": "https://forge/pr/7", "isDraft": false,
            "state": "OPEN", "additions": 1, "deletions": 0, "updatedAt": NOW,
            "headRefName": "fix/login", "baseRefName": "main", "author": { "login": "nxtvoid" },
            "commits": commits, "reviewThreads": { "nodes": [] },
        } } } });
        let core = json!({ "errors": errors, "data": { "repository": {
            "nameWithOwner": "o/r", "mergeCommitAllowed": true, "squashMergeAllowed": true,
            "rebaseMergeAllowed": true,
            "pullRequest": {
                "id": "PR_1", "mergeable": "MERGEABLE", "viewerCanUpdate": true, "body": "",
                "changedFiles": 1, "reviewRequests": { "nodes": [] },
                "latestReviews": { "nodes": [] }, "labels": { "nodes": [] }, "commits": commits,
            },
        } } });
        let summary = parse_graphql::<NumberData>(&summary.to_string())
            .and_then(|data| pull_request_by_number(data, now))?;
        let detail = parse_graphql::<detail::DetailData>(&core.to_string())
            .and_then(|data| detail::detail_from(data, now))?;
        Ok((summary.checks, detail.checks))
    }

    fn check(name: &str, status: &str, conclusion: Option<&str>) -> Value {
        json!({ "__typename": "CheckRun", "name": name, "status": status,
            "conclusion": conclusion, "detailsUrl": null })
    }

    fn passed(name: &str) -> Value {
        check(name, "COMPLETED", Some("SUCCESS"))
    }

    fn run(status: &str, updated_at: &str) -> Value {
        json!({ "status": status, "updatedAt": updated_at,
            "workflowRun": { "url": "https://forge/runs/1", "workflow": { "name": "CI" } } })
    }

    fn states(checks: &[PullRequestCheck]) -> Vec<(&str, ChecksState)> {
        checks
            .iter()
            .map(|check| (check.name.as_str(), check.state))
            .collect()
    }

    #[test]
    fn a_run_that_has_not_ended_keeps_the_commit_pending_at_every_stage() {
        use ChecksState::{Passing, Pending};
        let mut contexts = vec![passed("Vercel")];
        let queued = [run("QUEUED", "2026-12-26T17:26:18Z")];
        let going = [run("IN_PROGRESS", "2026-12-26T17:26:47Z")];
        let ended = [run("COMPLETED", "2026-12-26T17:40:03Z")];

        let (summary, checks) = read(&contexts, &queued, NOW);
        assert_eq!(states(&checks), [("Vercel", Passing), ("CI", Pending)]);
        assert_eq!(summary, Some(Pending), "waiting for its concurrency group");

        contexts.push(passed("Changes"));
        let (summary, checks) = read(&contexts, &going, NOW);
        assert_eq!(
            states(&checks),
            [("Vercel", Passing), ("Changes", Passing), ("CI", Pending)]
        );
        assert_eq!(
            summary,
            Some(Pending),
            "the jobs that need Changes don't exist yet"
        );

        contexts.push(check("Check (Linux)", "IN_PROGRESS", None));
        let (summary, checks) = read(&contexts, &going, NOW);
        assert_eq!(checks.len(), 3, "a running job already says it is pending");
        assert_eq!(summary, Some(Pending));

        contexts[2] = passed("Check (Linux)");
        let (summary, checks) = read(&contexts, &ended, NOW);
        assert_eq!(checks.len(), 3);
        assert!(checks.iter().all(|check| check.state == Passing));
        assert_eq!(summary, Some(Passing));
    }

    #[test]
    fn a_run_with_no_checks_at_all_is_pending_and_a_failure_shows_at_once() {
        let going = [run("QUEUED", "2026-12-26T17:26:18Z")];

        let (summary, checks) = read(&[], &going, NOW);
        assert_eq!(states(&checks), [("CI", ChecksState::Pending)]);
        assert_eq!(summary, Some(ChecksState::Pending));

        let failed = [check("Changes", "COMPLETED", Some("FAILURE"))];
        let (summary, checks) = read(&failed, &going, NOW);
        assert_eq!(checks[0].state, ChecksState::Failing);
        assert_eq!(summary, Some(ChecksState::Failing));
    }

    #[test]
    fn a_run_github_left_unfinished_stops_holding_the_commit_back() {
        let contexts = [passed("Vercel")];
        let stuck = [run("QUEUED", "2026-12-26T17:26:18Z")];

        let (waiting, _) = read(&contexts, &stuck, "2026-12-26T23:26:00Z");
        let (summary, checks) = read(&contexts, &stuck, "2026-12-26T23:27:00Z");

        assert_eq!(waiting, Some(ChecksState::Pending));
        assert_eq!(states(&checks), [("Vercel", ChecksState::Passing)]);
        assert_eq!(summary, Some(ChecksState::Passing));
    }

    /// What GitHub answers beside the data when a token can't read `field` of a commit.
    fn forbidden(field: &[&str]) -> Value {
        let mut path = vec![json!("repository"), json!("pullRequest"), json!("commits")];
        path.extend(field.iter().map(|part| json!(part)));
        json!([{ "type": "FORBIDDEN", "path": path,
            "message": "Resource not accessible by personal access token" }])
    }

    #[test]
    fn a_token_that_cannot_read_the_runs_still_reads_the_pull_request() {
        use ChecksState::{Passing, Pending};
        let contexts = [passed("Vercel")];

        for hidden in [
            Value::Null,
            json!({ "nodes": null }),
            json!({ "nodes": [null] }),
        ] {
            let (summary, checks) =
                answered(&contexts, hidden, forbidden(&["checkSuites"]), NOW).unwrap();
            assert_eq!(states(&checks), [("Vercel", Passing)]);
            assert_eq!(summary, Some(Passing));
        }

        let nameless = json!({ "nodes": [
            { "status": "QUEUED", "updatedAt": "2026-12-26T17:26:18Z", "workflowRun": null },
        ] });
        let errors = forbidden(&["checkSuites", "nodes", "workflowRun"]);
        let (summary, checks) = answered(&contexts, nameless, errors, NOW).unwrap();
        assert_eq!(
            states(&checks),
            [("Vercel", Passing), ("GitHub Actions", Pending)]
        );
        assert_eq!(summary, Some(Pending));
    }

    #[test]
    fn any_other_error_still_fails_the_read() {
        let contexts = [passed("Vercel")];
        let elsewhere = forbidden(&["statusCheckRollup"]);
        let mut outage = forbidden(&["checkSuites"]);
        outage[0]["type"] = json!("SERVICE_UNAVAILABLE");

        for errors in [elsewhere, outage] {
            assert!(answered(&contexts, Value::Null, errors, NOW).is_err());
        }
    }

    #[test]
    fn only_the_suites_of_actions_are_read() {
        for query in [
            PULL_REQUEST_QUERY,
            PULL_REQUEST_BY_NUMBER_QUERY,
            detail::CORE_QUERY,
        ] {
            assert_eq!(query.matches("checkSuites(").count(), 1);
            assert!(query.contains("filterBy: {appId: 15368}"));
        }
    }

    #[test]
    fn a_repository_without_runs_has_the_checks_of_its_apps() {
        let (summary, checks) = read(&[passed("Vercel")], &[], NOW);

        assert_eq!(states(&checks), [("Vercel", ChecksState::Passing)]);
        assert_eq!(summary, Some(ChecksState::Passing));
        assert_eq!(read(&[], &[], NOW).0, None);
    }
}
