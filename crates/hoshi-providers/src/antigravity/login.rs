//! Signing hoshi's Antigravity profile in and out. `agy acp --login` prints a Google link;
//! the page it leads to shows a code, which the user gives back and `agy` reads on its
//! stdin. It keeps the sign-in itself, in the profile's files: hoshi never sees a token.

use super::{Agent, HANDSHAKE_TIMEOUT, initialize_params, lock};
use crate::process::kill_tree;
use hoshi_core::ProviderSignInFailure;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Where Google sends the user once they signed in: a page that shows the code.
const CODE_REDIRECT: &str = "https://antigravity.google/oauth-callback";
const SIGN_IN_PAGE: &str = "https://accounts.google.com/o/oauth2/auth";
const LINK_TIMEOUT: Duration = Duration::from_secs(90);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(200);
const OUTPUT_TAIL_CHARS: usize = 600;

/// A Google sign-in waiting for the user to open its link and give back the code.
#[derive(Clone)]
pub struct AntigravitySignIn {
    inner: Arc<Inner>,
}

struct Inner {
    url: String,
    state: String,
    child: Mutex<Child>,
    pid: u32,
    /// Lets hoshi end it as it quits.
    _noted: crate::agent_processes::Noted,
    stdin: Mutex<Option<ChildStdin>>,
    /// Whether `agy` ended, and how, once it did.
    ended: Mutex<Receiver<bool>>,
    output: Arc<Mutex<String>>,
}

pub(super) fn start(mut command: Command) -> Result<AntigravitySignIn, ProviderSignInFailure> {
    command
        .arg("--login")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
    let pid = child.id();
    let noted = crate::agent_processes::Noted::new(pid);
    let stdin = child.stdin.take();
    let output = Arc::new(Mutex::new(String::new()));
    let (links, link) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        let output = output.clone();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(url) = sign_in_link(&line) {
                    let _ = links.send(url);
                } else {
                    keep_tail(&output, &line);
                }
            }
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let output = output.clone();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            for line in text.lines() {
                keep_tail(&output, line);
            }
        });
    }
    let child = Mutex::new(child);
    let url = match link.recv_timeout(LINK_TIMEOUT) {
        Ok(url) => url,
        Err(_) => {
            kill_tree(pid, &child);
            return Err(ProviderSignInFailure::Rejected {
                detail: Some(lock(&output).clone()).filter(|text| !text.is_empty()),
            });
        }
    };
    let state = query(&url, "state").unwrap_or_default();
    let (exits, ended) = mpsc::channel();
    let inner = Arc::new(Inner {
        url,
        state,
        child,
        pid,
        _noted: noted,
        stdin: Mutex::new(stdin),
        ended: Mutex::new(ended),
        output,
    });
    let watched = Arc::downgrade(&inner);
    thread::spawn(move || {
        loop {
            thread::sleep(POLL);
            let Some(inner) = watched.upgrade() else {
                return;
            };
            let status = lock(&inner.child).try_wait();
            match status {
                Ok(Some(status)) => {
                    let _ = exits.send(status.success());
                    return;
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = exits.send(false);
                    return;
                }
            }
        }
    });
    Ok(AntigravitySignIn { inner })
}

impl AntigravitySignIn {
    /// The Google page the user signs in on.
    pub fn url(&self) -> &str {
        &self.inner.url
    }

    /// Gives `agy` what the user pasted: the code the page showed, or that page's address.
    pub fn submit(&self, response: &str) -> Result<(), ProviderSignInFailure> {
        let Some(response) = login_response(&self.inner.state, response) else {
            return Err(ProviderSignInFailure::Rejected { detail: None });
        };
        let mut stdin = lock(&self.inner.stdin);
        let written = stdin.as_mut().is_some_and(|pipe| {
            pipe.write_all(format!("{response}\n").as_bytes())
                .and_then(|()| pipe.flush())
                .is_ok()
        });
        if written {
            Ok(())
        } else {
            Err(ProviderSignInFailure::Ended)
        }
    }

    /// Waits for `agy` to keep the sign-in, for `cancel` to turn true, or for the time to
    /// run out.
    pub fn wait(&self, cancel: &AtomicBool) -> Result<(), ProviderSignInFailure> {
        let deadline = Instant::now() + SIGN_IN_TIMEOUT;
        let ended = lock(&self.inner.ended);
        loop {
            if cancel.load(Ordering::SeqCst) {
                self.end();
                return Err(ProviderSignInFailure::Cancelled);
            }
            if Instant::now() >= deadline {
                self.end();
                return Err(ProviderSignInFailure::TimedOut);
            }
            match ended.recv_timeout(POLL) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    let detail = lock(&self.inner.output).clone();
                    return Err(ProviderSignInFailure::Rejected {
                        detail: Some(detail).filter(|text| !text.is_empty()),
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(ProviderSignInFailure::Ended),
            }
        }
    }

    fn end(&self) {
        lock(&self.inner.stdin).take();
        kill_tree(self.inner.pid, &self.inner.child);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        kill_tree(self.pid, &self.child);
    }
}

/// Signs the profile out, as `agy` does over ACP.
pub(super) fn sign_out(command: Command) -> Result<(), ProviderSignInFailure> {
    let mut agent = Agent::spawn(command).map_err(|_| ProviderSignInFailure::SpawnFailed)?;
    let connection = agent.connect(|_| {}, || {});
    let result = (|| {
        let initialized = connection
            .call("initialize", initialize_params(), HANDSHAKE_TIMEOUT)
            .map_err(|_| ProviderSignInFailure::Ended)?;
        if initialized["agentCapabilities"]["auth"]["logout"].is_null() {
            return Err(ProviderSignInFailure::Rejected { detail: None });
        }
        connection
            .call("logout", json!({}), SIGN_OUT_TIMEOUT)
            .map(|_| ())
            .map_err(|error| ProviderSignInFailure::Rejected {
                detail: Some(error.detail()),
            })
    })();
    connection.close();
    agent.kill();
    result
}

/// The Google link a line of `agy --login` gives, when it is one for this sign-in: Google's
/// page, sending back to the page that shows the code.
fn sign_in_link(line: &str) -> Option<String> {
    let url = line.trim();
    if !url.starts_with(SIGN_IN_PAGE) || url.contains(char::is_whitespace) {
        return None;
    }
    let redirect = query(url, "redirect_uri")?;
    (redirect == CODE_REDIRECT
        && query(url, "response_type").as_deref() == Some("code")
        && query(url, "state").is_some_and(|state| !state.is_empty()))
    .then(|| url.to_owned())
}

/// What `agy` reads for the code the user pasted: the code itself, or the code page's address
/// when it answers this sign-in. `None` for anything else, a line break included.
fn login_response(state: &str, response: &str) -> Option<String> {
    let value = response.trim();
    let code_like = !value.is_empty()
        && value.len() <= 2_048
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '~' | '-'));
    if code_like {
        return Some(value.to_owned());
    }
    let page = value.split('?').next()?;
    let answers = page == CODE_REDIRECT
        && !value.contains(char::is_whitespace)
        && query(value, "state").as_deref() == Some(state)
        && query(value, "code").is_some_and(|code| !code.is_empty());
    answers.then(|| value.to_owned())
}

/// The decoded value of `key` in `url`'s query.
fn query(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or_default();
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| percent_decode(value))
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = bytes
            .get(i + 1..i + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[i], escaped) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                i += 3;
                continue;
            }
            (b'+', _) => decoded.push(b' '),
            (byte, _) => decoded.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn keep_tail(output: &Mutex<String>, line: &str) {
    let mut output = lock(output);
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(line.trim_end());
    let chars = output.chars().count();
    if chars > OUTPUT_TAIL_CHARS {
        *output = output.chars().skip(chars - OUTPUT_TAIL_CHARS).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "  https://accounts.google.com/o/oauth2/auth?access_type=offline&client_id=app.apps.googleusercontent.com&code_challenge=abc&code_challenge_method=S256&prompt=consent&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&scope=openid&state=s123";

    #[test]
    fn the_sign_in_link_is_googles_page_sending_back_to_the_code_page() {
        assert_eq!(sign_in_link(LINK).as_deref(), Some(LINK.trim()));
        assert_eq!(
            sign_in_link("Open this link in a browser to log in with Google:"),
            None
        );
        let elsewhere = LINK.replace(
            "https%3A%2F%2Fantigravity.google%2Foauth-callback",
            "https%3A%2F%2Fexample.com%2Fcallback",
        );
        assert_eq!(sign_in_link(&elsewhere), None);
    }

    #[test]
    fn only_a_code_or_the_code_pages_address_for_this_sign_in_reaches_agy() {
        assert_eq!(
            login_response("s123", " 4/0Ab-cD_e.f~g \n").as_deref(),
            Some("4/0Ab-cD_e.f~g")
        );
        let page = "https://antigravity.google/oauth-callback?state=s123&code=4/0Ab";
        assert_eq!(login_response("s123", page).as_deref(), Some(page));
        assert_eq!(
            login_response(
                "s123",
                "https://antigravity.google/oauth-callback?state=other&code=4/0Ab"
            ),
            None
        );
        assert_eq!(login_response("s123", "code\nmore"), None);
        assert_eq!(login_response("s123", ""), None);
    }

    #[test]
    fn query_values_are_decoded() {
        assert_eq!(
            query(LINK.trim(), "redirect_uri").as_deref(),
            Some(CODE_REDIRECT)
        );
        assert_eq!(query(LINK.trim(), "missing"), None);
    }
}
