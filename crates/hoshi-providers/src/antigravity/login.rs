//! Signing hoshi's Antigravity profile in and out. For a personal Google account,
//! `agy acp --login` prints a Google link; the page it leads to shows a code, which the user
//! gives back and `agy` reads on its stdin. It keeps the sign-in itself, in the profile's
//! files: hoshi never sees a token.

use super::{Agent, HANDSHAKE_TIMEOUT, initialize_params, lock};
use crate::PendingSignIn;
use crate::agent_processes::{self, Identity};
use hoshi_core::ProviderSignInFailure;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Where Google sends the user once they signed in: a page that shows the code.
const CODE_REDIRECT: &str = "https://antigravity.google/oauth-callback";
const SIGN_IN_PAGE: &str = "https://accounts.google.com/o/oauth2/auth";
const LINK_TIMEOUT: Duration = Duration::from_secs(90);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(200);
/// How long what `agy` wrote last may take to be read once it ended.
const READ_SETTLE: Duration = Duration::from_secs(2);
/// How long an ended `agy` may take to be gone.
const REAP_WAIT: Duration = Duration::from_secs(2);
const OUTPUT_TAIL_CHARS: usize = 600;
const MAX_LINE_BYTES: u64 = 64 * 1024;
pub(super) const MAX_URL_LEN: usize = 16_384;
pub(super) const MAX_STATE_LEN: usize = 512;

/// A Google sign-in waiting for the user to open its link and give back the code.
pub(super) struct AntigravitySignIn {
    inner: Arc<Inner>,
}

struct Inner {
    url: String,
    state: String,
    child: Mutex<Child>,
    pid: u32,
    /// `None` when it couldn't be read as the process started.
    identity: Option<Identity>,
    /// Lets hoshi end it as it quits.
    _noted: crate::agent_processes::Noted,
    stdin: Mutex<Option<ChildStdin>>,
    /// Whether `agy` ended, and how, once it did.
    ended: Mutex<Receiver<bool>>,
    output: Arc<Mutex<String>>,
    readers: Mutex<Vec<JoinHandle<()>>>,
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
    let noted = agent_processes::Noted::new(pid);
    let identity = noted.identity();
    let stdin = child.stdin.take();
    let output = Arc::new(Mutex::new(String::new()));
    let (links, link) = mpsc::channel();
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let output = output.clone();
        readers.push(thread::spawn(move || {
            each_line(stdout, |line| {
                if let Some(url) = sign_in_link(line) {
                    let _ = links.send(url);
                } else {
                    keep_tail(&output, line);
                }
            });
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let output = output.clone();
        readers.push(thread::spawn(move || {
            each_line(stderr, |line| keep_tail(&output, line));
        }));
    }
    let child = Mutex::new(child);
    let url = match link.recv_timeout(LINK_TIMEOUT) {
        Ok(url) => url,
        Err(_) => {
            end_tree(identity, pid, &child);
            reap(&mut lock(&child));
            settle(readers);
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
        identity,
        _noted: noted,
        stdin: Mutex::new(stdin),
        ended: Mutex::new(ended),
        output,
        readers: Mutex::new(readers),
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

impl PendingSignIn for AntigravitySignIn {
    fn url(&self) -> &str {
        &self.inner.url
    }

    fn asks_for_code(&self) -> bool {
        true
    }

    /// Gives `agy` what the user pasted: the code the page showed, or that page's address.
    fn submit(&self, response: &str) -> Result<(), ProviderSignInFailure> {
        let Some(response) = login_response(&self.inner.state, response) else {
            return Err(ProviderSignInFailure::Rejected { detail: None });
        };
        let Some(mut pipe) = lock(&self.inner.stdin).take() else {
            return Err(ProviderSignInFailure::Ended);
        };
        let written = pipe
            .write_all(format!("{response}\n").as_bytes())
            .and_then(|()| pipe.flush());
        if written.is_ok() {
            Ok(())
        } else {
            Err(ProviderSignInFailure::Ended)
        }
    }

    /// Waits for `agy` to keep the sign-in, for `cancel` to turn true, or for the time to
    /// run out.
    fn wait(&self, cancel: &AtomicBool) -> Result<(), ProviderSignInFailure> {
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
                    settle(std::mem::take(&mut lock(&self.inner.readers)));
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
}

impl AntigravitySignIn {
    fn end(&self) {
        lock(&self.inner.stdin).take();
        end_tree(self.inner.identity, self.inner.pid, &self.inner.child);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        end_tree(self.identity, self.pid, &self.child);
        reap(
            self.child
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    }
}

/// Ends `agy` and what it started: by the identity it started with, else by its id while it
/// still runs, as an id it no longer holds may name another process. `child` stays locked
/// meanwhile, so nothing reaps it and its id can't be handed to another process.
fn end_tree(identity: Option<Identity>, pid: u32, child: &Mutex<Child>) {
    if identity.is_some_and(agent_processes::end) {
        return;
    }
    let mut child = lock(child);
    if matches!(child.try_wait(), Ok(None)) && !agent_processes::end_tree(pid) {
        let _ = child.kill();
    }
}

/// Waits a moment for an ended `agy` to be gone, so it leaves no zombie behind.
pub(super) fn reap(child: &mut Child) {
    let deadline = Instant::now() + REAP_WAIT;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits a moment for `readers` to read what `agy` wrote last.
pub(super) fn settle(readers: Vec<JoinHandle<()>>) {
    let deadline = Instant::now() + READ_SETTLE;
    for reader in readers {
        while !reader.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Hands `line` each line `source` gives, until it ends: a line too long comes in parts, and
/// what is not UTF-8 is replaced.
pub(super) fn each_line(source: impl Read, mut line: impl FnMut(&str)) {
    let mut reader = BufReader::new(source);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut buffer)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => line(&String::from_utf8_lossy(&buffer)),
        }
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
        if !offers_logout(&initialized) {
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

fn offers_logout(initialized: &Value) -> bool {
    !matches!(
        initialized["agentCapabilities"]["auth"]["logout"],
        Value::Null | Value::Bool(false)
    )
}

/// The Google link a line of `agy --login` gives, when it is one for this sign-in: Google's
/// page, sending back to the page that shows the code.
fn sign_in_link(line: &str) -> Option<String> {
    let url = line.trim();
    let plain = url.len() <= MAX_URL_LEN
        && url
            .strip_prefix(SIGN_IN_PAGE)
            .is_some_and(|rest| rest.starts_with('?'))
        && !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '#');
    if !plain {
        return None;
    }
    let state = query(url, "state")?;
    (query(url, "redirect_uri").as_deref() == Some(CODE_REDIRECT)
        && query(url, "response_type").as_deref() == Some("code")
        && !state.is_empty()
        && state.len() <= MAX_STATE_LEN
        && !state.contains(|c: char| c.is_whitespace() || c.is_control()))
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
        && value.len() <= MAX_URL_LEN
        && !value.contains(|c: char| c.is_whitespace() || c.is_control())
        && query(value, "state").as_deref() == Some(state)
        && query(value, "code").is_some_and(|code| !code.is_empty());
    answers.then(|| value.to_owned())
}

/// The decoded value of `key` in `url`'s query, when the query holds it once.
fn query(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or_default();
    let mut values = query.split('&').filter_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    });
    let value = values.next()?;
    values.next().is_none().then(|| percent_decode(value))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = bytes
            .get(i + 1..i + 3)
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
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

pub(super) fn keep_tail(output: &Mutex<String>, line: &str) {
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
        for forged in [
            LINK.replace("/o/oauth2/auth?", "/o/oauth2/authorize?"),
            format!("{LINK}#more"),
            format!("{LINK}&state=s456"),
            LINK.replace("state=s123", "state=s1%0A23"),
            LINK.replace("state=s123", &format!("state={}", "s".repeat(513))),
        ] {
            assert_eq!(sign_in_link(&forged), None, "{forged}");
        }
    }

    #[test]
    fn a_code_page_naming_its_code_twice_is_refused() {
        assert_eq!(
            login_response(
                "s123",
                "https://antigravity.google/oauth-callback?state=s123&code=4/0Ab&code=4/1Cd"
            ),
            None
        );
    }

    #[test]
    fn only_whole_escapes_are_decoded() {
        assert_eq!(percent_decode("a%2Fb%+ac%zz%4"), "a/b% ac%zz%4");
    }

    #[test]
    fn logout_counts_only_when_offered() {
        let initialized =
            |logout: Value| json!({ "agentCapabilities": { "auth": { "logout": logout } } });
        assert!(offers_logout(&initialized(json!({}))));
        assert!(!offers_logout(&initialized(json!(false))));
        assert!(!offers_logout(&initialized(Value::Null)));
    }

    #[test]
    fn every_line_is_read_whatever_it_holds() {
        let mut source = b"first \xff\n".to_vec();
        source.extend(vec![b'x'; MAX_LINE_BYTES as usize + 10]);
        source.extend(b"\nlast\n");
        let mut lines = Vec::new();
        each_line(source.as_slice(), |line| lines.push(line.to_owned()));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "first \u{fffd}\n");
        assert_eq!(lines[1].len(), MAX_LINE_BYTES as usize);
        assert_eq!(lines[3], "last\n");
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
