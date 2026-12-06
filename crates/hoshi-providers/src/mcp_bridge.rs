//! hoshi's MCP server over stdio, for an agent that reaches MCP servers only by starting them:
//! the hoshi program, started with [`FLAG`], hands each message it reads to the server over
//! HTTP and writes back what it answers.

use crate::McpServer;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

const FLAG: &str = "--mcp-bridge";
const URL: &str = "HOSHI_MCP_URL";
const AUTHORIZATION: &str = "HOSHI_MCP_AUTHORIZATION";
/// The server is on this machine; a call itself may wait on the user as long as it takes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs the bridge when the program was started as one, and gives the code to exit with.
pub fn serve() -> Option<i32> {
    if std::env::args_os().nth(1)? != FLAG {
        return None;
    }
    let (Ok(url), Ok(authorization)) = (std::env::var(URL), std::env::var(AUTHORIZATION)) else {
        return Some(2);
    };
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build(),
    );
    let post = |message: &str| -> Result<Option<String>, String> {
        let mut response = agent
            .post(&url)
            .header("Authorization", &authorization)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .send(message)
            .map_err(|error| error.to_string())?;
        match response.status().as_u16() {
            202 | 204 => Ok(None),
            200 => response
                .body_mut()
                .read_to_string()
                .map(Some)
                .map_err(|error| error.to_string()),
            status => Err(format!("hoshi's MCP server answered HTTP {status}")),
        }
    };
    bridge(
        std::io::stdin().lock(),
        &Mutex::new(std::io::stdout()),
        post,
    );
    Some(0)
}

/// Hands every line of `input` to `post` at once, each on a thread of its own so a long call
/// holds up no other, and writes what it answers to `output`, a line each.
fn bridge(
    input: impl BufRead,
    output: &Mutex<impl Write + Send>,
    post: impl Fn(&str) -> Result<Option<String>, String> + Sync,
) {
    let write = |line: &str| {
        let mut output = output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writeln!(output, "{line}").and_then(|()| output.flush());
    };
    std::thread::scope(|scope| {
        for line in input.lines() {
            let Ok(line) = line else {
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            let (post, write) = (&post, &write);
            scope.spawn(move || match post(&line) {
                Ok(Some(answer)) => write(answer.trim()),
                Ok(None) => {}
                Err(error) => {
                    let id = serde_json::from_str::<Value>(&line)
                        .ok()
                        .and_then(|message| message.get("id").cloned());
                    if let Some(id) = id {
                        let failed = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32603, "message": error },
                        });
                        write(&failed.to_string());
                    }
                }
            });
        }
    });
}

/// hoshi's MCP server as ACP describes one the agent starts: `program`, run as the bridge.
pub(crate) fn stdio_server(program: &Path, server: &McpServer) -> Value {
    json!({
        "name": crate::MCP_SERVER_NAME,
        "command": program,
        "args": [FLAG],
        "env": [
            { "name": URL, "value": server.url },
            { "name": AUTHORIZATION, "value": server.authorization },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_gets_its_answer_and_a_failed_one_an_error() {
        let input = "{\"id\":1,\"method\":\"tools/list\"}\n\n\
                     {\"method\":\"notifications/initialized\"}\n\
                     {\"id\":2,\"method\":\"tools/call\"}\n";
        let output = Mutex::new(Vec::new());
        bridge(input.as_bytes(), &output, |line| {
            let message: Value = serde_json::from_str(line).unwrap();
            match message["id"].as_i64() {
                None => Ok(None),
                Some(1) => Ok(Some(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n".into(),
                )),
                Some(_) => Err("down".into()),
            }
        });
        let written = String::from_utf8(output.into_inner().unwrap()).unwrap();
        let mut answers: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        answers.sort_by_key(|answer| answer["id"].as_i64());
        assert_eq!(
            answers,
            [
                json!({ "jsonrpc": "2.0", "id": 1, "result": {} }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "error": { "code": -32603, "message": "down" },
                }),
            ]
        );
    }

    #[test]
    fn the_agent_starts_the_bridge_with_the_server_it_reaches() {
        let server = McpServer {
            url: "http://127.0.0.1:4100/mcp".into(),
            authorization: "Bearer t".into(),
        };
        let described = stdio_server(Path::new("/opt/hoshi/hoshi"), &server);
        assert_eq!(described["command"], "/opt/hoshi/hoshi");
        assert_eq!(described["args"], json!(["--mcp-bridge"]));
        assert_eq!(
            described["env"],
            json!([
                { "name": "HOSHI_MCP_URL", "value": "http://127.0.0.1:4100/mcp" },
                { "name": "HOSHI_MCP_AUTHORIZATION", "value": "Bearer t" },
            ])
        );
    }
}
