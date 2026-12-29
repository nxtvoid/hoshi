//! The Pipelines runs behind a pull request's checks: the logs of what failed, and running
//! them again.

use super::{Bitbucket, Method, PAGE_LEN, encode, read_reply, repository_path};
use crate::{CheckLogs, ForgeError, RepositoryRef, StepLog};
use hoshi_core::PullRequestCheck;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;

/// A run keeps a log per step; these many failed ones say enough at once.
const MAX_STEPS: usize = 3;
/// What is kept of a log's end while it is read, and how much of it is read at most.
const TAIL_BYTES: usize = 256 * 1024;
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const RESULTS_ORIGIN: &str = "https://bitbucket.org/";

#[derive(Debug, Deserialize)]
struct Named {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunState {
    name: Option<String>,
    result: Option<Named>,
}

#[derive(Debug, Deserialize)]
struct Pipeline {
    uuid: String,
    state: Option<RunState>,
    #[serde(default)]
    has_variables: Option<bool>,
    #[serde(default)]
    target: Value,
}

#[derive(Debug, Deserialize)]
struct Step {
    uuid: String,
    name: Option<String>,
    started_on: Option<String>,
    state: Option<RunState>,
}

fn result_of(state: Option<&RunState>) -> Option<String> {
    let state = state?;
    let result = state.result.as_ref().and_then(|result| result.name.clone());
    result.or_else(|| state.name.clone())
}

impl Pipeline {
    fn completed(&self) -> bool {
        let name = self.state.as_ref().and_then(|state| state.name.as_deref());
        name == Some("COMPLETED")
    }

    fn built(&self, head: &str) -> bool {
        self.target["commit"]["hash"]
            .as_str()
            .is_some_and(|hash| !head.is_empty() && hash.starts_with(head))
    }

    /// What starts it again as it ran; `None` when the API can't repeat it. Variables are
    /// not read back, and Bitbucket picks a branch's own pipeline from the branch.
    fn rerun_target(&self) -> Option<Value> {
        if self.has_variables == Some(true) {
            return None;
        }
        let target = &self.target;
        let commit = json!({ "type": "commit", "hash": target["commit"]["hash"].as_str()? });
        let selector = &target["selector"];
        let custom = selector["type"] == "custom";
        match target["type"].as_str()? {
            "pipeline_pullrequest_target" => Some(json!({
                "type": "pipeline_pullrequest_target",
                "source": target["source"].as_str()?,
                "destination": target["destination"].as_str()?,
                "destination_commit": { "hash": target["destination_commit"]["hash"].as_str()? },
                "commit": commit,
                "pullrequest": { "id": target["pullrequest"]["id"].as_u64()? },
                "selector": {
                    "type": selector["type"].as_str()?,
                    "pattern": selector["pattern"].as_str()?,
                },
            })),
            "pipeline_ref_target" => {
                let mut again = json!({
                    "type": "pipeline_ref_target",
                    "ref_type": target["ref_type"].as_str()?,
                    "ref_name": target["ref_name"].as_str()?,
                    "commit": commit,
                });
                if custom {
                    again["selector"] =
                        json!({ "type": "custom", "pattern": selector["pattern"].as_str()? });
                }
                Some(again)
            }
            "pipeline_commit_target" if custom => Some(json!({
                "type": "pipeline_commit_target",
                "commit": commit,
                "selector": { "type": "custom", "pattern": selector["pattern"].as_str()? },
            })),
            _ => None,
        }
    }
}

impl Step {
    fn result(&self) -> Option<String> {
        result_of(self.state.as_ref())
    }

    fn ran(&self) -> bool {
        self.started_on.is_some()
            && !matches!(self.result().as_deref(), Some("NOT_RUN" | "SKIPPED"))
    }

    fn failed(&self) -> bool {
        self.ran() && matches!(self.result().as_deref(), Some("FAILED" | "ERROR"))
    }

    fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.uuid.clone())
    }
}

/// The run a check links to, when it is one of `repository`. Bitbucket links it by its path,
/// or in the fragment of `addon/pipelines/home`.
fn run_number(repository: &RepositoryRef, check: &PullRequestCheck) -> Option<u32> {
    let path = check.url.as_deref()?.strip_prefix(RESULTS_ORIGIN)?;
    let mut parts = path.splitn(3, '/');
    let (owner, name, page) = (parts.next()?, parts.next()?, parts.next()?);
    if !owner.eq_ignore_ascii_case(&repository.owner)
        || !name.eq_ignore_ascii_case(&repository.name)
    {
        return None;
    }
    let number = page
        .strip_prefix("pipelines/results/")
        .or_else(|| page.strip_prefix("addon/pipelines/home#!/results/"))?;
    number.split(['/', '#', '?']).next()?.parse().ok()
}

fn not_a_pipeline(check: &PullRequestCheck) -> ForgeError {
    let link = match &check.url {
        Some(url) => format!("; its page is {url}"),
        None => String::new(),
    };
    ForgeError::Rejected(format!(
        "{} isn't a Bitbucket Pipelines run of this repository{link}",
        check.name
    ))
}

/// The last `lines` lines of `text`, and whether any were left out.
fn last_lines(text: &str, lines: usize) -> (String, bool) {
    let text = text.trim_end();
    let total = text.lines().count();
    let kept: Vec<&str> = text.lines().skip(total.saturating_sub(lines)).collect();
    (kept.join("\n"), total > lines)
}

/// `text` without terminal colors and the lines a progress bar wrote over.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if chars.next_if_eq(&'[').is_some() {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            '\r' if chars.peek().is_some_and(|next| *next != '\n') => {
                let line = out.rfind('\n').map_or(0, |at| at + 1);
                out.truncate(line);
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

impl Bitbucket {
    fn pipeline(&self, repository: &RepositoryRef, number: u32) -> Result<Pipeline, ForgeError> {
        self.get(&format!(
            "{}/pipelines/{number}",
            repository_path(repository)
        ))
    }

    /// The end of a step's log; `None` when it wrote none. Bitbucket redirects to the file's
    /// storage, where the sign-in doesn't follow.
    fn step_log(&self, path: &str) -> Result<Option<(String, bool)>, ForgeError> {
        let mut answer = self.call(Method::Get, path, None)?;
        if answer.status().as_u16() == 404 {
            return Ok(None);
        }
        if !answer.status().is_success() {
            return Err(match read_reply(answer)?.into_result() {
                Err(error) => error,
                Ok(_) => ForgeError::Unexpected("no log".into()),
            });
        }
        let mut reader = answer.body_mut().as_reader().take(MAX_LOG_BYTES);
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = vec![0; 64 * 1024];
        let mut cut = false;
        loop {
            let read = reader
                .read(&mut chunk)
                .map_err(|error| ForgeError::Network(error.to_string()))?;
            if read == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..read]);
            if tail.len() > 2 * TAIL_BYTES {
                tail.drain(..tail.len() - TAIL_BYTES);
                cut = true;
            }
        }
        Ok(Some((plain(&String::from_utf8_lossy(&tail)), cut)))
    }

    pub(super) fn pipeline_logs(
        &self,
        repository: &RepositoryRef,
        check: &PullRequestCheck,
        lines: usize,
    ) -> Result<CheckLogs, ForgeError> {
        let number = run_number(repository, check).ok_or_else(|| not_a_pipeline(check))?;
        let pipeline = self.pipeline(repository, number)?;
        let path = format!(
            "{}/pipelines/{}/steps",
            repository_path(repository),
            encode(&pipeline.uuid)
        );
        let steps: Vec<Step> = self.get_all(&format!("{path}?pagelen={PAGE_LEN}"))?;
        let failed: Vec<&Step> = steps.iter().filter(|step| step.failed()).collect();
        let shown: Vec<&Step> = if failed.is_empty() {
            steps.iter().rfind(|step| step.ran()).into_iter().collect()
        } else {
            failed.iter().copied().take(MAX_STEPS).collect()
        };
        let each = (lines / shown.len().max(1)).max(1);
        let mut logs = Vec::new();
        for step in &shown {
            let log = self.step_log(&format!("{path}/{}/log", encode(&step.uuid)))?;
            let (log, truncated) = match log {
                Some((text, cut)) => {
                    let (text, dropped) = last_lines(&text, each);
                    (Some(text).filter(|text| !text.is_empty()), cut || dropped)
                }
                None => (None, false),
            };
            logs.push(StepLog {
                name: step.name(),
                result: step.result(),
                log,
                truncated,
            });
        }
        Ok(CheckLogs {
            result: result_of(pipeline.state.as_ref()),
            steps: logs,
            also_failed: failed
                .iter()
                .skip(MAX_STEPS)
                .map(|step| step.name())
                .collect(),
        })
    }

    /// Starts the check's pipeline again whole: Bitbucket's API can't run only what failed.
    pub(super) fn rerun_pipeline(
        &self,
        repository: &RepositoryRef,
        check: &PullRequestCheck,
        head: &str,
    ) -> Result<String, ForgeError> {
        #[derive(Deserialize)]
        struct Started {
            build_number: u32,
        }
        let number = run_number(repository, check).ok_or_else(|| not_a_pipeline(check))?;
        let pipeline = self.pipeline(repository, number)?;
        let refused = |reason: &str| Err(ForgeError::Rejected(reason.to_owned()));
        if !pipeline.built(head) {
            return refused(
                "this check's pipeline built another commit than the pull request's head",
            );
        }
        if !pipeline.completed() {
            return refused("this pipeline is still running");
        }
        let Some(target) = pipeline.rerun_target() else {
            return refused(
                "Bitbucket's API can't repeat this pipeline as it ran, as with one started with variables: it has to be run again on its page",
            );
        };
        let text = self.request(
            Method::Post,
            &format!("{}/pipelines/", repository_path(repository)),
            Some(&json!({ "target": target })),
        )?;
        let started: Started = serde_json::from_str(&text)
            .map_err(|error| ForgeError::Unexpected(error.to_string()))?;
        Ok(format!(
            "{RESULTS_ORIGIN}{}/{}/pipelines/results/{}",
            repository.owner, repository.name, started.build_number
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeApi, repository};
    use hoshi_core::ChecksState;

    fn check(url: &str) -> PullRequestCheck {
        PullRequestCheck {
            name: "Tests".into(),
            state: ChecksState::Failing,
            skipped: false,
            url: Some(url.into()),
        }
    }

    const RUN: &str = "https://bitbucket.org/acme/shop/pipelines/results/7";

    #[test]
    fn only_links_to_this_repositorys_runs_name_one() {
        for url in [
            RUN,
            "https://bitbucket.org/Acme/shop/addon/pipelines/home#!/results/7",
            "https://bitbucket.org/acme/shop/pipelines/results/7/steps/1",
        ] {
            assert_eq!(run_number(&repository(), &check(url)), Some(7), "{url}");
        }
        for url in [
            "https://bitbucket.org/acme/other/pipelines/results/7",
            "https://bitbucket.org.example.com/acme/shop/pipelines/results/7",
            "https://ci.example.com/acme/shop/pipelines/results/7",
            "https://bitbucket.org/acme/shop/pipelines/results/x",
        ] {
            assert_eq!(run_number(&repository(), &check(url)), None, "{url}");
        }
    }

    #[test]
    fn reads_the_end_of_each_failed_steps_log() {
        let api = FakeApi::start([
            (
                "GET /repositories/acme/shop/pipelines/7",
                200,
                r#"{"uuid":"{p}","state":{"name":"COMPLETED","result":{"name":"FAILED"}}}"#,
            ),
            (
                "GET /repositories/acme/shop/pipelines/%7Bp%7D/steps?pagelen=50",
                200,
                r#"{"values":[
                    {"uuid":"{a}","name":"Lint","started_on":"x","state":{"name":"COMPLETED","result":{"name":"SUCCESSFUL"}}},
                    {"uuid":"{b}","name":"Test","started_on":"x","state":{"name":"COMPLETED","result":{"name":"FAILED"}}},
                    {"uuid":"{c}","name":"Types","started_on":"x","state":{"name":"COMPLETED","result":{"name":"ERROR"}}},
                    {"uuid":"{d}","name":"Deploy","state":{"name":"COMPLETED","result":{"name":"NOT_RUN"}}}
                ]}"#,
            ),
            (
                "GET /repositories/acme/shop/pipelines/%7Bp%7D/steps/%7Bb%7D/log",
                200,
                "one\ntwo\n\u{1b}[31mthree\u{1b}[0m\n",
            ),
            (
                "GET /repositories/acme/shop/pipelines/%7Bp%7D/steps/%7Bc%7D/log",
                404,
                "",
            ),
        ]);

        let logs = api
            .bitbucket()
            .pipeline_logs(&repository(), &check(RUN), 4)
            .unwrap();

        assert_eq!(logs.result.as_deref(), Some("FAILED"));
        assert!(logs.also_failed.is_empty());
        let steps: Vec<_> = logs
            .steps
            .iter()
            .map(|step| (step.name.as_str(), step.log.as_deref(), step.truncated))
            .collect();
        assert_eq!(
            steps,
            [("Test", Some("two\nthree"), true), ("Types", None, false)]
        );
    }

    fn pipeline(state: &str, extra: &str) -> String {
        format!(
            r#"{{"uuid":"{{p}}","state":{{"name":"{state}"}},{extra}"target":{{"type":"pipeline_ref_target","ref_type":"branch","ref_name":"fix/login","selector":{{"type":"branches","pattern":"**"}},"commit":{{"hash":"1234567890abcdef"}}}}}}"#
        )
    }

    fn rerun(run: &str, head: &str) -> (Result<String, ForgeError>, Vec<(String, String)>) {
        let api = FakeApi::start([
            ("GET /repositories/acme/shop/pipelines/7", 200, run),
            (
                "POST /repositories/acme/shop/pipelines/",
                201,
                r#"{"build_number":8}"#,
            ),
        ]);
        let answer = api
            .bitbucket()
            .rerun_pipeline(&repository(), &check(RUN), head);
        (answer, api.requests())
    }

    #[test]
    fn runs_a_finished_pipeline_of_the_head_again() {
        let (answer, requests) = rerun(&pipeline("COMPLETED", ""), "1234567890ab");
        assert_eq!(
            answer.as_deref(),
            Ok("https://bitbucket.org/acme/shop/pipelines/results/8")
        );
        let body: Value = serde_json::from_str(&requests[1].1).unwrap();
        assert_eq!(
            body,
            json!({ "target": {
                "type": "pipeline_ref_target",
                "ref_type": "branch",
                "ref_name": "fix/login",
                "commit": { "type": "commit", "hash": "1234567890abcdef" },
            } })
        );

        for (run, head) in [
            (pipeline("COMPLETED", ""), "abcdef123456"),
            (pipeline("COMPLETED", ""), ""),
            (pipeline("IN_PROGRESS", ""), "1234567890ab"),
            (
                pipeline("COMPLETED", r#""has_variables":true,"#),
                "1234567890ab",
            ),
        ] {
            let (answer, requests) = rerun(&run, head);
            assert!(matches!(answer, Err(ForgeError::Rejected(_))), "{answer:?}");
            assert_eq!(requests.len(), 1, "nothing was started");
        }
    }

    #[test]
    fn a_pull_requests_pipeline_is_repeated_on_the_same_commits() {
        let pipeline: Pipeline = serde_json::from_value(json!({
            "uuid": "{p}",
            "target": {
                "type": "pipeline_pullrequest_target",
                "source": "fix/login",
                "destination": "main",
                "destination_commit": { "type": "commit", "hash": "bbb" },
                "commit": { "type": "commit", "hash": "aaa", "links": {} },
                "pullrequest": { "id": 3, "title": "Fix" },
                "selector": { "type": "pull-requests", "pattern": "**" },
            },
        }))
        .unwrap();
        assert_eq!(
            pipeline.rerun_target(),
            Some(json!({
                "type": "pipeline_pullrequest_target",
                "source": "fix/login",
                "destination": "main",
                "destination_commit": { "hash": "bbb" },
                "commit": { "type": "commit", "hash": "aaa" },
                "pullrequest": { "id": 3 },
                "selector": { "type": "pull-requests", "pattern": "**" },
            }))
        );
    }

    #[test]
    fn logs_lose_their_colors_and_overwritten_lines() {
        assert_eq!(plain("a\r\n10%\r50%\rdone\n"), "a\ndone\n");
        assert_eq!(plain("\u{1b}[1;32mok\u{1b}[0m"), "ok");
    }
}
