//! Commands `agy` starts as daemons, such as a dev server: its prompt ends while they run,
//! and they live as long as its process. Those still running when a turn completes are the
//! thread's background commands, and `agy` answers by itself when one ends.

use hoshi_core::{BackgroundTask, ProviderOutput};
use serde_json::Value;
use std::collections::HashSet;

const DESCRIPTION_MAX_CHARS: usize = 200;
/// The tool `agy` wakes itself later with; its call stays open until then.
const SCHEDULE_TOOL: &str = "schedule";

#[derive(Debug, Default)]
pub(super) struct Daemons {
    /// The daemons running, oldest first.
    running: Vec<BackgroundTask>,
    /// Whether a completed turn left them in the background, so their end is news.
    reported: bool,
    /// The calls open that `agy` answers by itself once they end: a scheduled wake, or a
    /// command it waits on beyond its prompt.
    awaited: HashSet<String>,
}

impl Daemons {
    /// Follows a call's update; what to report when a daemon left in the background ended.
    pub(super) fn update(&mut self, update: &Value) -> Vec<ProviderOutput> {
        let Some(id) = update["toolCallId"].as_str() else {
            return Vec::new();
        };
        let status = update["status"].as_str();
        if matches!(status, Some("completed" | "failed")) || is_daemon(update) {
            self.awaited.remove(id);
        } else if is_awaited(update) {
            self.awaited.insert(id.to_owned());
        }
        let known = self.running.iter().position(|task| task.task_id == id);
        match (known, status) {
            (Some(at), Some("completed" | "failed")) => {
                self.running.remove(at);
                if !self.reported {
                    return Vec::new();
                }
                self.reported = !self.running.is_empty();
                vec![
                    ProviderOutput::BackgroundTaskEnded {
                        task_id: id.to_owned(),
                        tool_use_id: Some(id.to_owned()),
                        failed: status == Some("failed"),
                    },
                    self.report(),
                ]
            }
            (None, Some("completed" | "failed")) => Vec::new(),
            (None, _) if is_daemon(update) => {
                let input = &update["rawInput"];
                let description = [&input["toolSummary"], &input["CommandLine"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .find(|text| !text.is_empty())
                    .unwrap_or_default();
                self.running.push(BackgroundTask {
                    task_id: id.to_owned(),
                    tool_call_id: Some(id.to_owned()),
                    description: crate::truncate(description, DESCRIPTION_MAX_CHARS),
                    started_at: chrono::Utc::now().timestamp_millis().max(0) as u64,
                });
                if self.reported {
                    vec![self.report()]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    /// The daemons a completed turn leaves running, from now on news when they end; `None`
    /// when none runs.
    pub(super) fn settle(&mut self) -> Option<ProviderOutput> {
        if self.running.is_empty() {
            return None;
        }
        self.reported = true;
        Some(self.report())
    }

    /// Whether `agy` has work of its own ahead, which it answers by itself once done.
    pub(super) fn awaits(&self) -> bool {
        !self.awaited.is_empty()
    }

    pub(super) fn runs(&self, id: &str) -> bool {
        self.running.iter().any(|task| task.task_id == id)
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.running
            .iter()
            .map(|task| task.task_id.clone())
            .collect()
    }

    fn report(&self) -> ProviderOutput {
        ProviderOutput::BackgroundTasks {
            tasks: self.running.clone(),
            waiting: false,
        }
    }
}

fn is_daemon(update: &Value) -> bool {
    update["kind"] == "execute" && update["rawInput"]["IsDaemon"] == true
}

fn is_awaited(update: &Value) -> bool {
    let schedule = update["name"] == SCHEDULE_TOOL
        || matches!(
            update["title"].as_str(),
            Some("Run schedule" | "Running schedule")
        );
    schedule || (update["kind"] == "execute" && !is_daemon(update))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn command(id: &str, status: &str, daemon: bool) -> Value {
        json!({
            "toolCallId": id, "kind": "execute", "status": status,
            "rawInput": { "CommandLine": "python -m http.server 8765", "IsDaemon": daemon,
                "toolSummary": "Local web server" },
        })
    }

    #[test]
    fn a_daemon_that_outlives_its_turn_is_news_when_it_ends() {
        let mut daemons = Daemons::default();
        assert!(
            daemons
                .update(&command("call-1", "in_progress", true))
                .is_empty()
        );
        assert!(
            daemons
                .update(&command("call-2", "in_progress", false))
                .is_empty()
        );
        assert!(
            daemons
                .update(&command("call-3", "in_progress", true))
                .is_empty()
        );
        assert!(
            daemons
                .update(&command("call-3", "completed", true))
                .is_empty()
        );
        let Some(ProviderOutput::BackgroundTasks {
            tasks,
            waiting: false,
        }) = daemons.settle()
        else {
            panic!("the server runs on");
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].description, "Local web server");
        assert_eq!(daemons.ids(), ["call-1"]);

        let ended = daemons.update(&command("call-1", "failed", true));
        assert_eq!(
            ended,
            [
                ProviderOutput::BackgroundTaskEnded {
                    task_id: "call-1".into(),
                    tool_use_id: Some("call-1".into()),
                    failed: true,
                },
                ProviderOutput::BackgroundTasks {
                    tasks: Vec::new(),
                    waiting: false,
                },
            ]
        );
        assert!(daemons.ids().is_empty());
    }

    #[test]
    fn a_wake_agy_scheduled_or_a_command_it_waits_on_is_work_ahead() {
        let mut daemons = Daemons::default();
        daemons.update(&command("call-1", "in_progress", true));
        assert!(!daemons.awaits(), "a daemon runs, but agy waits on nothing");
        daemons.update(&json!({
            "toolCallId": "call-2", "name": "schedule", "kind": "other",
            "title": "Run schedule", "status": "in_progress",
        }));
        daemons.update(&command("call-3", "in_progress", false));
        assert!(daemons.awaits());
        daemons.update(&json!({ "toolCallId": "call-2", "status": "completed" }));
        assert!(daemons.awaits());
        daemons.update(&command("call-3", "completed", false));
        assert!(!daemons.awaits());
    }

    #[test]
    fn a_command_later_told_a_daemon_is_no_longer_awaited() {
        let mut daemons = Daemons::default();
        daemons.update(&json!({
            "toolCallId": "call-1", "kind": "execute", "status": "pending",
        }));
        assert!(daemons.awaits());
        daemons.update(&command("call-1", "in_progress", true));
        assert!(!daemons.awaits());
        assert!(daemons.runs("call-1"));
    }

    #[test]
    fn daemons_started_after_all_ended_are_news_only_once_a_turn_leaves_them() {
        let mut daemons = Daemons::default();
        daemons.update(&command("call-1", "in_progress", true));
        daemons.settle();
        assert_eq!(
            daemons.update(&command("call-1", "completed", true)).len(),
            2
        );
        assert!(
            daemons
                .update(&command("call-2", "in_progress", true))
                .is_empty()
        );
    }

    #[test]
    fn a_turn_without_daemons_leaves_nothing_behind() {
        let mut daemons = Daemons::default();
        daemons.update(&command("call-1", "in_progress", false));
        assert_eq!(daemons.settle(), None);
    }
}
