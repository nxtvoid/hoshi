//! Commands `agy` starts as daemons, such as a dev server: its prompt ends while they run,
//! and they live as long as its process. Those still running when a turn completes are the
//! thread's background commands, and `agy` answers by itself when one ends.

use hoshi_core::{BackgroundTask, ProviderOutput};
use serde_json::Value;

const DESCRIPTION_MAX_CHARS: usize = 200;

#[derive(Debug, Default)]
pub(super) struct Daemons {
    /// The daemons running, oldest first.
    running: Vec<BackgroundTask>,
    /// Whether a completed turn left them in the background, so their end is news.
    reported: bool,
}

impl Daemons {
    /// Follows a call's update; what to report when a daemon left in the background ended.
    pub(super) fn update(&mut self, update: &Value) -> Vec<ProviderOutput> {
        let Some(id) = update["toolCallId"].as_str() else {
            return Vec::new();
        };
        let status = update["status"].as_str();
        let known = self.running.iter().position(|task| task.task_id == id);
        match (known, status) {
            (Some(at), Some("completed" | "failed")) => {
                self.running.remove(at);
                if !self.reported {
                    return Vec::new();
                }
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
    fn a_turn_without_daemons_leaves_nothing_behind() {
        let mut daemons = Daemons::default();
        daemons.update(&command("call-1", "in_progress", false));
        assert_eq!(daemons.settle(), None);
    }
}
