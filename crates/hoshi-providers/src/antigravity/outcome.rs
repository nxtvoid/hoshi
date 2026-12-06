//! How a prompt really ended. `agy` tells of a failed request to Google's API, a spent quota
//! included, as a message and an `end_turn`; its conversation's database ends the turn with
//! an error step, which this reads.

use chrono::{DateTime, SecondsFormat, Utc};
use hoshi_core::TurnFailure;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::Duration;

const ERROR_STEP: i64 = 17;
const REPLY_STEP: i64 = 15;
const DONE_STATUS: i64 = 3;
/// The error's text leads the step; a stack trace follows it.
const PAYLOAD_MAX_BYTES: i64 = 16_384;
const BUSY_TIMEOUT: Duration = Duration::from_millis(100);

/// A conversation's database, and the last step it held before the prompt.
pub(super) struct SessionLog {
    file: PathBuf,
    start: i64,
}

impl SessionLog {
    /// The log of the conversation in `file`, read before a prompt.
    pub(super) fn before_prompt(file: PathBuf) -> Option<Self> {
        if !file.exists() {
            return Some(Self { file, start: -1 });
        }
        let start = read(&file, |database| {
            let tables: i64 = database.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'steps'",
                [],
                |row| row.get(0),
            )?;
            if tables == 0 {
                return Ok(-1);
            }
            database.query_row("SELECT coalesce(max(idx), -1) FROM steps", [], |row| {
                row.get(0)
            })
        })?;
        Some(Self { file, start })
    }

    /// Whether the prompt's last step is a reply the agent finished.
    pub(super) fn replied(&self) -> bool {
        read(&self.file, |database| {
            database
                .query_row(
                    "SELECT step_type, status FROM steps
                     WHERE idx > ?1 ORDER BY idx DESC LIMIT 1",
                    [self.start],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
        })
        .flatten()
            == Some((REPLY_STEP, DONE_STATUS))
    }

    /// The text of the error step the prompt ended on, if it ended on one.
    pub(super) fn error(&self) -> Option<String> {
        let payload: Option<Vec<u8>> = read(&self.file, |database| {
            database
                .query_row(
                    "SELECT substr(step_payload, 1, ?1) FROM steps
                     WHERE idx > ?2 AND step_type = ?3
                       AND idx = (SELECT max(idx) FROM steps WHERE idx > ?2)",
                    (PAYLOAD_MAX_BYTES, self.start, ERROR_STEP),
                    |row| row.get(0),
                )
                .optional()
        })?;
        payload.map(|payload| String::from_utf8_lossy(&payload).into_owned())
    }
}

fn read<T>(file: &Path, query: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
    let database = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    database.busy_timeout(BUSY_TIMEOUT).ok()?;
    query(&database).ok()
}

/// Why a prompt that stopped for `stop_reason` failed, given the error step it ended on;
/// `None` when it didn't. `agy` stops with `refusal` only when the quota is spent.
pub(super) fn failure(
    stop_reason: &str,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Option<TurnFailure> {
    if error.is_none() && stop_reason != "refusal" {
        return None;
    }
    let text = error.unwrap_or_default();
    let api = api_error(text);
    let resets_at = || resets_at(text, now);
    if stop_reason == "refusal"
        || field(text, "reason").is_some_and(|reason| reason == "QUOTA_EXHAUSTED")
    {
        return Some(TurnFailure::UsageLimited {
            detail: api
                .as_ref()
                .map_or_else(|| "QUOTA_EXHAUSTED".to_owned(), |api| api.message.clone()),
            resets_at: resets_at(),
        });
    }
    if let Some(url) = verification_url(text) {
        let message = api.map_or_else(String::new, |api| api.message);
        return Some(TurnFailure::ProviderError {
            detail: format!("{message} {url}").trim().to_owned(),
        });
    }
    let Some(api) = api else {
        return Some(TurnFailure::ProviderError {
            detail: "agy ended the turn on an error".into(),
        });
    };
    Some(
        if api.http_status == 429 || api.status == "RESOURCE_EXHAUSTED" {
            TurnFailure::UsageLimited {
                detail: api.message,
                resets_at: resets_at(),
            }
        } else if api.http_status >= 500 {
            TurnFailure::Overloaded {
                detail: api.message,
            }
        } else {
            TurnFailure::ProviderError {
                detail: api.message,
            }
        },
    )
}

/// An error of Google's API, as `agy` writes it in an error step.
#[derive(Debug, PartialEq, Eq)]
struct ApiError {
    http_status: u16,
    message: String,
    status: String,
}

/// The API error in `text`: `Error 429, Message: …, Status: RESOURCE_EXHAUSTED`, or
/// `RESOURCE_EXHAUSTED (code 429): …`.
fn api_error(text: &str) -> Option<ApiError> {
    full_api_error(text).or_else(|| short_api_error(text))
}

fn full_api_error(text: &str) -> Option<ApiError> {
    text.match_indices("Error ")
        .find_map(|(start, _)| full_api_error_at(&text[start + "Error ".len()..]))
}

fn full_api_error_at(rest: &str) -> Option<ApiError> {
    let http_status = rest.get(..3)?.parse().ok()?;
    let rest = rest.get(3..)?.strip_prefix(", Message: ")?;
    let end = rest.find(", Status: ")?;
    let message = rest[..end].trim().to_owned();
    let status = rest[end + ", Status: ".len()..]
        .split([',', '\n'])
        .next()?
        .trim()
        .to_owned();
    Some(ApiError {
        http_status,
        message,
        status,
    })
}

fn short_api_error(text: &str) -> Option<ApiError> {
    text.match_indices(" (code ")
        .find_map(|(marker, _)| short_api_error_at(text, marker))
}

fn short_api_error_at(text: &str, marker: usize) -> Option<ApiError> {
    let status: String = text[..marker]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_uppercase() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let rest = &text[marker + " (code ".len()..];
    let http_status = rest.get(..3)?.parse().ok()?;
    let message: String = rest
        .get(3..)?
        .strip_prefix("): ")?
        .chars()
        .take_while(|c| !c.is_control())
        .collect();
    (!status.is_empty()).then(|| ApiError {
        http_status,
        message: message.trim().to_owned(),
        status,
    })
}

/// The page where Google asks the user to verify their account before it serves them.
fn verification_url(text: &str) -> Option<String> {
    if !text.contains("VALIDATION_REQUIRED") {
        return None;
    }
    let start = text.find("\"validation_url\"")?;
    let rest = &text[start + "\"validation_url\"".len()..];
    let rest = rest
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let url = &rest[..rest.find('"')?];
    url.starts_with("https://")
        .then(|| url.replace("\\u0026", "&"))
}

/// When the quota resets: the time Google gave, else now plus the delay it gave.
fn resets_at(text: &str, now: DateTime<Utc>) -> Option<String> {
    if let Some(at) =
        field(text, "quotaResetTimeStamp").and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
    {
        return Some(
            at.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        );
    }
    let stated = text.find("Resets in ").map(|start| {
        text[start + "Resets in ".len()..]
            .chars()
            .take_while(|c| !c.is_whitespace() && !c.is_control())
            .collect::<String>()
    });
    let delay = [
        field(text, "quotaResetDelay"),
        field(text, "retryDelay"),
        stated,
    ]
    .into_iter()
    .flatten()
    .find_map(|delay| go_duration(delay.trim_end_matches('.')))?;
    let at = now.checked_add_signed(chrono::Duration::from_std(delay).ok()?)?;
    Some(at.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// The value of `key` in `text`, written either way `agy` writes it: `key:value`, as Go prints
/// a map, or `"key": "value"`, as in JSON.
fn field(text: &str, key: &str) -> Option<String> {
    text.match_indices(key).find_map(|(start, _)| {
        let rest = &text[start + key.len()..];
        let rest = rest.strip_prefix('"').unwrap_or(rest).trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let value: String = match rest.strip_prefix('"') {
            Some(quoted) => quoted.chars().take_while(|c| *c != '"').collect(),
            None => rest
                .chars()
                .take_while(|c| {
                    !c.is_whitespace() && !c.is_control() && !matches!(c, ']' | ',' | '}')
                })
                .collect(),
        };
        (!value.is_empty()).then_some(value)
    })
}

/// A duration as Go writes one, such as `1h4m42.5s`.
fn go_duration(text: &str) -> Option<Duration> {
    let mut total = 0.0;
    let mut rest = text;
    while !rest.is_empty() {
        let number_end = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let amount: f64 = rest[..number_end].parse().ok()?;
        rest = &rest[number_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let unit = match &rest[..unit_end] {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" | "µs" | "μs" => 1e-6,
            "ns" => 1e-9,
            _ => return None,
        };
        total += amount * unit;
        rest = &rest[unit_end..];
    }
    Duration::try_from_secs_f64(total)
        .ok()
        .filter(|duration| !duration.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_spent_quota_is_a_usage_limit_that_resets_when_google_says() {
        let text = "\u{1}\u{2}Error 429, Message: Quota exhausted for test model., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.ErrorInfo domain:googleapis.com metadata:map[quotaResetDelay:3600s quotaResetTimeStamp:2026-12-04T11:05:00Z] reason:QUOTA_EXHAUSTED]]\ngoroutine 1";
        assert_eq!(
            failure("end_turn", Some(text), now()),
            Some(TurnFailure::UsageLimited {
                detail: "Quota exhausted for test model.".into(),
                resets_at: Some("2026-12-04T11:05:00Z".into()),
            })
        );
        let short = "\u{12}RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 4m42s.\u{1a}HTTP 429";
        assert_eq!(
            failure("end_turn", Some(short), now()),
            Some(TurnFailure::UsageLimited {
                detail: "Individual quota reached. Resets in 4m42s.".into(),
                resets_at: Some("2026-12-04T10:04:42Z".into()),
            })
        );
        assert_eq!(
            failure("refusal", None, now()),
            Some(TurnFailure::UsageLimited {
                detail: "QUOTA_EXHAUSTED".into(),
                resets_at: None,
            })
        );
    }

    #[test]
    fn other_api_errors_tell_whether_a_later_try_may_work() {
        assert_eq!(
            failure(
                "end_turn",
                Some(
                    "Error 502, Message: Bad Gateway: Failed to connect to backend API, Status: 502 Bad Gateway, Details: []"
                ),
                now(),
            ),
            Some(TurnFailure::Overloaded {
                detail: "Bad Gateway: Failed to connect to backend API".into(),
            })
        );
        assert_eq!(
            failure(
                "end_turn",
                Some(
                    "Error 400, Message: Request contains an invalid argument., Status: INVALID_ARGUMENT, Details: []"
                ),
                now(),
            ),
            Some(TurnFailure::ProviderError {
                detail: "Request contains an invalid argument.".into(),
            })
        );
        assert_eq!(failure("end_turn", None, now()), None);
    }

    #[test]
    fn a_verification_google_asks_for_carries_its_page() {
        let text = "Verification Required\u{12}PERMISSION_DENIED (code 403): Verify your account to continue.\u{1a}HTTP 403 Forbidden\n\n{\"error\":{\"code\":403,\"status\":\"PERMISSION_DENIED\",\"details\":[{\"@type\":\"type.googleapis.com/google.rpc.ErrorInfo\",\"reason\":\"VALIDATION_REQUIRED\",\"metadata\":{\"validation_url\":\"https://accounts.google.com/verify?a=1\\u0026b=2\"}}]}}";
        assert_eq!(
            failure("end_turn", Some(text), now()),
            Some(TurnFailure::ProviderError {
                detail:
                    "Verify your account to continue. https://accounts.google.com/verify?a=1&b=2"
                        .into(),
            })
        );
    }

    #[test]
    fn only_an_error_step_the_prompt_ended_on_counts() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("session.db");
        let _ = std::fs::remove_file(&file);
        let database = Connection::open(&file).unwrap();
        database
            .execute_batch(
                "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, status integer,
                 step_payload blob);
                 INSERT INTO steps VALUES (0, 17, 3, CAST('Error 500, Message: old, Status: INTERNAL' AS BLOB));",
            )
            .unwrap();
        let log = SessionLog::before_prompt(file.clone()).unwrap();
        assert_eq!(log.error(), None);
        let add = |idx: i64, kind: i64, payload: &str| {
            database
                .execute(
                    "INSERT INTO steps VALUES (?1, ?2, 3, CAST(?3 AS BLOB))",
                    (idx, kind, payload),
                )
                .unwrap();
        };
        add(1, 14, "prompt");
        add(2, 17, "Error 503, Message: busy, Status: UNAVAILABLE");
        assert_eq!(
            log.error().as_deref(),
            Some("Error 503, Message: busy, Status: UNAVAILABLE")
        );
        add(3, 15, "answer");
        assert_eq!(log.error(), None);
        drop(database);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn go_durations_read_in_all_their_units() {
        assert_eq!(
            go_duration("1h4m42.5s"),
            Some(Duration::from_secs_f64(3882.5))
        );
        assert_eq!(go_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(go_duration("soon"), None);
        assert_eq!(go_duration(&format!("{}h", "9".repeat(30))), None);
    }

    #[test]
    fn a_quota_google_tells_of_in_json_resets_when_it_says() {
        let body = |metadata: &str| {
            format!(
                "RESOURCE_EXHAUSTED (code 429): Quota exhausted for test model.\u{1a}HTTP 429\n\n{{\"error\":{{\"code\":429,\"details\":[{{\"@type\":\"type.googleapis.com/google.rpc.ErrorInfo\",\"metadata\":{{{metadata}}},\"reason\":\"QUOTA_EXHAUSTED\"}},{{\"@type\":\"type.googleapis.com/google.rpc.RetryInfo\",\"retryDelay\":\"42s\"}}],\"status\":\"RESOURCE_EXHAUSTED\"}}}}"
            )
        };
        let limited = |resets_at: &str| {
            Some(TurnFailure::UsageLimited {
                detail: "Quota exhausted for test model.".into(),
                resets_at: Some(resets_at.into()),
            })
        };
        assert_eq!(
            failure(
                "end_turn",
                Some(&body("\"quotaResetTimeStamp\": \"2026-12-04T11:05:00Z\"")),
                now()
            ),
            limited("2026-12-04T11:05:00Z")
        );
        assert_eq!(
            failure(
                "end_turn",
                Some(&body(
                    "\"quotaResetDelay\":\"3600s\",\"quotaResetTimeStamp\":\"soon\""
                )),
                now()
            ),
            limited("2026-12-04T11:00:00Z")
        );
        assert_eq!(
            failure("end_turn", Some(&body("")), now()),
            limited("2026-12-04T10:00:42Z")
        );
    }

    #[test]
    fn a_database_without_steps_yet_still_tells_the_prompts_error() {
        let file = std::env::temp_dir().join(format!("hoshi-agy-fresh-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let database = Connection::open(&file).unwrap();
        database
            .execute_batch("CREATE TABLE other (id integer);")
            .unwrap();
        let log = SessionLog::before_prompt(file.clone()).expect("a log before steps exist");
        database
            .execute_batch(
                "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, status integer,
                 step_payload blob);
                 INSERT INTO steps VALUES (0, 17, 3, CAST('Error 503, Message: busy, Status: UNAVAILABLE' AS BLOB));",
            )
            .unwrap();
        assert!(log.error().is_some());
        drop(database);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn a_prompt_replied_when_its_last_step_is_a_finished_reply() {
        let file = std::env::temp_dir().join(format!("hoshi-agy-steps-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let database = Connection::open(&file).unwrap();
        database
            .execute_batch(
                "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, status integer,
                 step_payload blob);
                 INSERT INTO steps VALUES (0, 14, 3, NULL), (1, 15, 3, NULL);",
            )
            .unwrap();
        let log = SessionLog::before_prompt(file.clone()).unwrap();
        assert!(!log.replied());
        database
            .execute("INSERT INTO steps VALUES (2, 15, 1, NULL)", [])
            .unwrap();
        assert!(!log.replied());
        database
            .execute("UPDATE steps SET status = 3 WHERE idx = 2", [])
            .unwrap();
        assert!(log.replied());
        drop(database);
        let _ = std::fs::remove_file(file);
    }
}
