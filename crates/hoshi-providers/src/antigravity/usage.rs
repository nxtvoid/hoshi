//! The plan's limits, as `agy usage --json` reads them. Each group of models, such as Gemini or
//! Claude and GPT, has a 5-hour and a weekly limit of its own.

use super::lock;
use crate::process::kill_tree;
use crate::version::Version;
use hoshi_core::{UsageLimits, UsageWindow, UsageWindowKind};
use serde_json::Value;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

/// The first release with `agy usage`.
pub(super) const MIN_VERSION: Version = (1, 5, 22);
const TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_LIMIT: u64 = 256 * 1024;

/// Runs `command`, an `agy usage --json`, and reads the limits it prints.
pub(super) fn read(mut command: Command) -> Option<UsageLimits> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let pid = child.id();
    let child = Mutex::new(child);
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = String::new();
        let _ = stdout.take(OUTPUT_LIMIT).read_to_string(&mut output);
        let _ = sender.send(output);
    });
    let output = receiver.recv_timeout(TIMEOUT).ok();
    if output.is_none() {
        kill_tree(pid, &child);
    }
    let succeeded = lock(&child).wait().is_ok_and(|status| status.success());
    parse(&output.filter(|_| succeeded)?)
}

/// The limits in `agy usage --json`'s output; `None` when it reports none.
pub(super) fn parse(output: &str) -> Option<UsageLimits> {
    let output: Value = serde_json::from_str(output.trim()).ok()?;
    if output["status"] != "SUCCESS" {
        return None;
    }
    let windows: Vec<UsageWindow> = output["command"]["data"]["groups"]
        .as_array()?
        .iter()
        .flat_map(|group| {
            let model = group_name(group["name"].as_str().unwrap_or_default());
            let mut windows: Vec<UsageWindow> = group["buckets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|bucket| window(bucket, model.clone()))
                .collect();
            windows.sort_by_key(|window| window.kind != UsageWindowKind::Session);
            windows
        })
        .collect();
    (!windows.is_empty()).then(|| UsageLimits {
        windows,
        ..UsageLimits::default()
    })
}

fn window(bucket: &Value, model: Option<String>) -> Option<UsageWindow> {
    let (kind, window_minutes) = match bucket["window"].as_str()? {
        "5h" => (UsageWindowKind::Session, 5 * 60),
        "weekly" => (UsageWindowKind::Weekly, 7 * 24 * 60),
        _ => return None,
    };
    let left = bucket["remaining_fraction"]
        .as_f64()
        .filter(|left| left.is_finite())?;
    let resets_at = bucket["reset_time"]
        .as_str()
        .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|at| at.timestamp() > 0))
        .map(str::to_owned);
    Some(UsageWindow {
        kind,
        model,
        used_percent: ((1. - left) * 100.).round().clamp(0., 100.) as u8,
        window_minutes,
        resets_at,
    })
}

/// A group as the limits name it: "Gemini Models" is Gemini.
fn group_name(name: &str) -> Option<String> {
    let name = name.trim();
    let short = name
        .len()
        .checked_sub(" models".len())
        .filter(|at| name.is_char_boundary(*at))
        .map(|at| name.split_at(at))
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case(" models"))
        .map_or(name, |(short, _)| short.trim_end());
    (!short.is_empty()).then(|| short.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"","command":{"name":"usage","data":{"groups":[
        {"name":"Gemini Models","buckets":[
            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.8033066391944885,"reset_time":"2026-12-09T02:11:18Z"},
            {"id":"gemini-5h","window":"5h","remaining_fraction":0.9990445375442505,"reset_time":"2026-12-05T22:04:30Z"}]},
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
            {"id":"3p-daily","window":"daily","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn each_group_of_models_has_its_own_limits() {
        let limits = parse(OUTPUT).unwrap();
        let window = |kind, model: &str| {
            limits
                .windows
                .iter()
                .find(|window| window.kind == kind && window.model.as_deref() == Some(model))
                .cloned()
        };
        let order: Vec<_> = limits
            .windows
            .iter()
            .map(|window| (window.model.as_deref().unwrap_or_default(), window.kind))
            .collect();
        assert_eq!(
            order,
            [
                ("Gemini", UsageWindowKind::Session),
                ("Gemini", UsageWindowKind::Weekly),
                ("Claude and GPT", UsageWindowKind::Session),
            ]
        );
        assert_eq!(
            window(UsageWindowKind::Weekly, "Gemini"),
            Some(UsageWindow {
                kind: UsageWindowKind::Weekly,
                model: Some("Gemini".into()),
                used_percent: 20,
                window_minutes: 10_080,
                resets_at: Some("2026-12-09T02:11:18Z".into()),
            })
        );
        assert_eq!(
            window(UsageWindowKind::Session, "Gemini").map(|window| window.used_percent),
            Some(0)
        );
        let untouched = window(UsageWindowKind::Session, "Claude and GPT").unwrap();
        assert_eq!((untouched.used_percent, untouched.resets_at), (0, None));
    }

    #[test]
    fn a_failed_read_has_no_limits() {
        assert_eq!(parse(r#"{"status":"ERROR"}"#), None);
        assert_eq!(parse("Please sign in"), None);
        assert_eq!(
            parse(r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#),
            None
        );
    }
}
