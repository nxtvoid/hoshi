//! One-off control requests: the CLI starts without a prompt, answers, and exits, which
//! costs no tokens.

use crate::process::hide_console;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_GRACE: Duration = Duration::from_secs(2);
const KILL_GRACE: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(100);

/// The CLI's answer to `request`, asked from `cwd`. `None` when it can't answer in time.
pub(crate) fn ask(
    binary: &Path,
    cwd: &Path,
    request_id: &'static str,
    request: Value,
) -> Option<Value> {
    ask_within(binary, cwd, request_id, request, TIMEOUT)
}

/// Like `ask`, giving up after `timeout`.
pub(crate) fn ask_within(
    binary: &Path,
    cwd: &Path,
    request_id: &'static str,
    request: Value,
    timeout: Duration,
) -> Option<Value> {
    ask_command(
        stream_command(binary, cwd),
        request_id,
        request,
        timeout,
        EXIT_GRACE,
    )
}

pub(super) fn machine_init(binary: &Path, id: &'static str) -> Option<Value> {
    let mut command = stream_command(binary, &std::env::temp_dir());
    command
        .args([
            "--settings",
            r#"{"disableAllHooks":true}"#,
            "--strict-mcp-config",
        ])
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .env("CLAUDE_CODE_AUTO_CONNECT_IDE", "0");
    ask_command(
        command,
        id,
        json!({"subtype":"initialize"}),
        Duration::from_secs(25),
        EXIT_GRACE,
    )
}

fn stream_command(binary: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(binary);
    crate::updater::with_search_path(&mut command);
    command
        .current_dir(cwd)
        .args(["-p", "--input-format", "stream-json"])
        .args(["--output-format", "stream-json", "--verbose"])
        .arg("--no-session-persistence");
    command
}

fn ask_command(
    mut command: Command,
    request_id: &'static str,
    request: Value,
    timeout: Duration,
    exit_grace: Duration,
) -> Option<Value> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_console(&mut command);
    let mut child = command.spawn().ok()?;
    let message = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    });
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{message}");
    }
    let stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut answer = None;
        while answer.is_none() && matches!(reader.read_until(b'\n', &mut line), Ok(1..)) {
            answer = response(&String::from_utf8_lossy(&line), request_id);
            line.clear();
        }
        let _ = sender.send(answer);
        let _ = io::copy(&mut reader, &mut io::sink());
    });
    let answer = receiver.recv_timeout(timeout).ok().flatten();
    thread::spawn(move || end_within(child, exit_grace, KILL_GRACE));
    answer
}

/// Ends a CLI whose stdin is closed as the Agent SDK does: it gets time to exit on its own,
/// then is asked to, and only then killed. Killed at once, it could die mid-way through
/// refreshing its sign-in, after the server spent the old token and before the new one was
/// saved, which signs every Claude Code out.
pub(crate) fn let_exit(child: Child) {
    end_within(child, EXIT_GRACE, KILL_GRACE);
}

fn end_within(mut child: Child, exit_grace: Duration, kill_grace: Duration) {
    if exits_within(&mut child, exit_grace) {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    if !exits_within(&mut child, kill_grace) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn exits_within(child: &mut Child, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) if Instant::now() >= deadline => return false,
            Ok(None) => thread::sleep(EXIT_POLL),
        }
    }
}

/// The successful answer to `request_id` in a line of output; other lines are `None`.
pub(crate) fn response(line: &str, request_id: &str) -> Option<Value> {
    let mut value: Value = serde_json::from_str(line).ok()?;
    let response = &value["response"];
    if value["type"] != "control_response"
        || response["request_id"] != request_id
        || response["subtype"] != "success"
    {
        return None;
    }
    Some(value["response"]["response"].take())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_processes::tests::long_running;
    use std::fs;
    use std::path::PathBuf;

    const CONTROL_DIR: &str = "HOSHI_TEST_CONTROL_DIR";
    const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn a_cli_that_exits_on_its_own_is_not_signalled() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "exit"]);
            command
        } else {
            Command::new("true")
        };
        let started = Instant::now();

        end_within(command.spawn().unwrap(), Duration::from_secs(5), KILL_GRACE);

        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_cli_that_keeps_running_is_asked_to_end_then_killed() {
        let exit_grace = Duration::from_millis(200);
        let kill_grace = Duration::from_secs(2);
        let child = long_running().spawn().unwrap();
        let started = Instant::now();

        end_within(child, exit_grace, kill_grace);

        let elapsed = started.elapsed();
        assert!(elapsed >= exit_grace, "{elapsed:?}");
        if cfg!(unix) {
            assert!(
                elapsed < exit_grace + kill_grace,
                "TERM ends it: {elapsed:?}"
            );
        }
    }

    fn wait_for(path: &Path) -> bool {
        let deadline = Instant::now() + SIGNAL_TIMEOUT;
        while !path.try_exists().unwrap() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// The child process the control test starts to write more than a pipe holds.
    #[test]
    fn chatty_cli() {
        let Some(dir) = std::env::var_os(CONTROL_DIR).map(PathBuf::from) else {
            return;
        };
        let request: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
        let answer = json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": request["request_id"], "response": { "ok": true } },
        });
        let mut stdout = io::stdout().lock();
        // The test harness can leave its banner on the same line.
        writeln!(stdout, "\n{answer}").unwrap();
        stdout.flush().unwrap();

        assert!(wait_for(&dir), "caller did not receive the answer");
        stdout.write_all(&vec![b'x'; 1024 * 1024]).unwrap();
        stdout.flush().unwrap();
        fs::File::create_new(dir.join("done")).unwrap();
    }

    #[test]
    fn the_answer_comes_back_at_once_and_the_cli_still_finishes_writing() {
        let dir = std::env::temp_dir().join(format!("hoshi-control-{}", uuid::Uuid::new_v4()));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "claude::control::tests::chatty_cli",
            "--test-threads=1",
        ]);
        command.env(CONTROL_DIR, &dir);

        let answer = ask_command(
            command,
            "hoshi-test",
            json!({}),
            TIMEOUT,
            SIGNAL_TIMEOUT * 2,
        );
        assert_eq!(answer, Some(json!({ "ok": true })));

        fs::create_dir(&dir).unwrap();
        let done = dir.join("done");
        let finished = wait_for(&done);
        let _ = fs::remove_file(done);
        let _ = fs::remove_dir(dir);
        assert!(
            finished,
            "no completion marker after releasing the CLI to write"
        );
    }
}
