//! Signing hoshi's Antigravity profile in with Gemini Enterprise. `agy acp` answers
//! `authenticate` once Google sends the browser back to a page it serves on this machine. It
//! runs hoshi as its browser, so hoshi learns the sign-in link and opens it itself; a user
//! whose browser can't reach that page pastes the address it ended on, which hoshi checks and
//! hands to `agy`.

use super::login::{MAX_STATE_LEN, MAX_URL_LEN, each_line, keep_tail, settle};
use super::profile::Profile;
use super::{Agent, HANDSHAKE_TIMEOUT, initialize_params, lock};
use crate::jsonrpc::Connection;
use crate::{PendingSignIn, sign_in_link};
use hoshi_core::ProviderSignInFailure;
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

/// How `agy` prints the link when it has no browser to open it in.
const PRINTED_LINK: &str = "Open the following link to authenticate the ACP server: ";
const SIGN_IN_ORIGIN: &str = "https://accounts.google.com";
const SIGN_IN_PATH: &str = "/o/oauth2/v2/auth";
const GOOGLE_ISSUER: &str = "https://accounts.google.com";
/// `agy` unpacks itself on each start, which takes about a minute on Windows, before it
/// answers at all.
const LINK_TIMEOUT: Duration = Duration::from_secs(150);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);

type Outcome = Result<(), ProviderSignInFailure>;

/// A Gemini Enterprise sign-in waiting for the user to finish it in their browser.
pub(super) struct LoopbackSignIn {
    /// Empty when `agy` was signed in already.
    url: String,
    redirect: Option<Url>,
    state: String,
    agent: Mutex<Agent>,
    connection: Connection,
    outcome: Mutex<Receiver<Outcome>>,
    /// What `outcome` gave before the user had the link.
    settled: Mutex<Option<Outcome>>,
    forwarded: AtomicBool,
    profile: Profile,
    output: Arc<Mutex<String>>,
}

/// The link `agy` asks the user to sign in on, and where Google sends the browser back to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Authorization {
    url: String,
    redirect: Url,
    state: String,
}

/// Starts `agy acp` with `command` and asks it to authenticate with `method_id`; the browser
/// it runs is the hoshi program at `browser`, when there is one.
pub(super) fn start(
    mut command: Command,
    browser: Option<&Path>,
    profile: Profile,
    method_id: &'static str,
) -> Result<LoopbackSignIn, ProviderSignInFailure> {
    let link_file = profile.sign_in_link();
    let _ = std::fs::remove_file(&link_file);
    if let Some(browser) = browser.and_then(sign_in_link::browser_command) {
        command
            .env("BROWSER", browser)
            .env(sign_in_link::FILE_VARIABLE, &link_file);
    }
    let mut agent = Agent::spawn(command).map_err(|_| ProviderSignInFailure::SpawnFailed)?;
    let output = Arc::new(Mutex::new(String::new()));
    let (links, link) = mpsc::channel();
    let mut readers = Vec::new();
    if let Some(stderr) = agent.stderr.take() {
        let (links, output) = (links.clone(), output.clone());
        readers.push(thread::spawn(move || {
            each_line(stderr, |line| match link_in_output(line) {
                Some(found) => {
                    let _ = links.send(found);
                }
                None => keep_tail(&output, line),
            });
        }));
    }
    let printed = links.clone();
    let connection = agent.connect_with_lines(
        |_| {},
        move |line| {
            if let Some(found) = printed_link(line) {
                let _ = printed.send(found);
            }
        },
        || {},
    );
    let (outcomes, outcome) = mpsc::channel();
    authenticate(connection.clone(), method_id, outcomes);
    let mut waited = LoopbackSignIn {
        url: String::new(),
        redirect: None,
        state: String::new(),
        agent: Mutex::new(agent),
        connection,
        outcome: Mutex::new(outcome),
        settled: Mutex::default(),
        forwarded: AtomicBool::new(false),
        profile,
        output,
    };
    let deadline = Instant::now() + LINK_TIMEOUT;
    loop {
        let written = std::fs::read_to_string(&link_file)
            .ok()
            .and_then(|line| sign_in_link::link_in(&line));
        let found = [written, link.try_recv().ok()]
            .into_iter()
            .flatten()
            .find_map(|found| authorization(&found));
        if let Some(found) = found {
            let _ = std::fs::remove_file(&link_file);
            waited.url = found.url;
            waited.redirect = Some(found.redirect);
            waited.state = found.state;
            return Ok(waited);
        }
        let ended = lock(&waited.outcome).recv_timeout(POLL);
        match ended {
            Ok(Ok(())) => {
                waited.succeeded();
                *lock(&waited.settled) = Some(Ok(()));
                return Ok(waited);
            }
            Ok(Err(reason)) => {
                waited.end();
                settle(readers);
                return Err(waited.explained(reason));
            }
            Err(RecvTimeoutError::Disconnected) => {
                waited.end();
                return Err(ProviderSignInFailure::Ended);
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                waited.end();
                settle(readers);
                return Err(waited.explained(ProviderSignInFailure::Rejected { detail: None }));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Initializes `agy` and asks it to authenticate, in the background; how that ends arrives on
/// `outcomes`.
fn authenticate(connection: Connection, method_id: &'static str, outcomes: Sender<Outcome>) {
    thread::spawn(move || {
        let answered = connection
            .call("initialize", initialize_params(), HANDSHAKE_TIMEOUT)
            .and_then(|_| {
                connection.call(
                    "authenticate",
                    json!({ "methodId": method_id }),
                    SIGN_IN_TIMEOUT,
                )
            });
        let outcome = answered.map(|_| ()).map_err(|error| {
            if error.code == 0 {
                ProviderSignInFailure::Ended
            } else {
                ProviderSignInFailure::Rejected {
                    detail: Some(error.detail()).filter(|detail| !detail.is_empty()),
                }
            }
        });
        let _ = outcomes.send(outcome);
    });
}

impl PendingSignIn for LoopbackSignIn {
    fn url(&self) -> &str {
        &self.url
    }

    /// Hands `agy` the address the browser ended on, for a browser that couldn't reach it.
    fn submit(&self, response: &str) -> Result<(), ProviderSignInFailure> {
        let Some(redirect) = &self.redirect else {
            return Err(ProviderSignInFailure::Ended);
        };
        let callback = callback(redirect, &self.state, response)
            .ok_or(ProviderSignInFailure::Rejected { detail: None })?;
        if self.forwarded.swap(true, Ordering::SeqCst) {
            return Err(ProviderSignInFailure::Rejected { detail: None });
        }
        if forward(&callback) {
            Ok(())
        } else {
            self.end();
            Err(ProviderSignInFailure::Ended)
        }
    }

    fn wait(&self, cancel: &AtomicBool) -> Result<(), ProviderSignInFailure> {
        if let Some(settled) = lock(&self.settled).take() {
            return settled;
        }
        let deadline = Instant::now() + SIGN_IN_TIMEOUT;
        let outcome = lock(&self.outcome);
        loop {
            if cancel.load(Ordering::SeqCst) {
                self.end();
                return Err(ProviderSignInFailure::Cancelled);
            }
            if Instant::now() >= deadline {
                self.end();
                return Err(ProviderSignInFailure::TimedOut);
            }
            match outcome.recv_timeout(POLL) {
                Ok(Ok(())) => {
                    self.succeeded();
                    return Ok(());
                }
                Ok(Err(reason)) => {
                    self.end();
                    return Err(self.explained(reason));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.end();
                    return Err(ProviderSignInFailure::Ended);
                }
            }
        }
    }
}

impl LoopbackSignIn {
    fn succeeded(&self) {
        self.profile.remember_sign_in();
        self.end();
    }

    fn end(&self) {
        self.connection.close();
        lock(&self.agent).kill();
    }

    /// `reason`, with what `agy` printed when it gave no detail of its own.
    fn explained(&self, reason: ProviderSignInFailure) -> ProviderSignInFailure {
        match reason {
            ProviderSignInFailure::Rejected { detail: None } => ProviderSignInFailure::Rejected {
                detail: Some(lock(&self.output).clone()).filter(|text| !text.is_empty()),
            },
            other => other,
        }
    }
}

impl Drop for LoopbackSignIn {
    fn drop(&mut self) {
        self.end();
    }
}

/// The link a line `agy` wrote to stderr gives: printed, or as hoshi's browser wrote it.
fn link_in_output(line: &str) -> Option<String> {
    printed_link(line).or_else(|| sign_in_link::link_in(line))
}

fn printed_link(line: &str) -> Option<String> {
    line.trim_end_matches(['\r', '\n'])
        .strip_prefix(PRINTED_LINK)
        .map(str::to_owned)
}

/// The link, when it is Google's sign-in page for this machine: it sends the browser back to
/// a port of `127.0.0.1` with one state.
fn authorization(link: &str) -> Option<Authorization> {
    if link.len() > MAX_URL_LEN || link.contains(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(link).ok()?;
    let plain = url.origin().ascii_serialization() == SIGN_IN_ORIGIN
        && url.path() == SIGN_IN_PATH
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    let state = only(&url, "state")?;
    let redirect = only(&url, "redirect_uri")?;
    let fits = plain
        && only(&url, "response_type").as_deref() == Some("code")
        && !state.is_empty()
        && state.len() <= MAX_STATE_LEN
        && !state.contains(char::is_whitespace);
    if !fits {
        return None;
    }
    let port = redirect
        .strip_prefix("http://127.0.0.1:")?
        .strip_suffix('/')
        .filter(|port| {
            (1..=5).contains(&port.len())
                && !port.starts_with('0')
                && port.chars().all(|c| c.is_ascii_digit())
        })?
        .parse::<u16>()
        .ok()?;
    if port < 1024 {
        return None;
    }
    Some(Authorization {
        url: link.to_owned(),
        redirect: Url::parse(&redirect).ok()?,
        state,
    })
}

/// The address the user pasted, when it is where Google sent the browser back for this
/// sign-in, with its one answer.
fn callback(redirect: &Url, state: &str, response: &str) -> Option<Url> {
    let response = response.trim();
    if response.len() > MAX_URL_LEN {
        return None;
    }
    let url = Url::parse(response).ok()?;
    let here = url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.origin() == redirect.origin()
        && url.path() == redirect.path()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    if !here || only(&url, "state").as_deref() != Some(state) {
        return None;
    }
    let (codes, errors) = (all(&url, "code"), all(&url, "error"));
    let answered = matches!(
        (codes.as_slice(), errors.as_slice()),
        ([one], []) | ([], [one]) if !one.is_empty()
    );
    let issuers = all(&url, "iss");
    let from_google = match issuers.as_slice() {
        [] => true,
        [issuer] => issuer == GOOGLE_ISSUER,
        _ => false,
    };
    (answered && from_google).then_some(url)
}

fn all(url: &Url, key: &str) -> Vec<String> {
    url.query_pairs()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
        .collect()
}

fn only(url: &Url, key: &str) -> Option<String> {
    let mut values = all(url, key);
    (values.len() == 1).then(|| values.remove(0))
}

/// Delivers `callback` to the page `agy` serves, as the browser would have; whether it took
/// it.
fn forward(callback: &Url) -> bool {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(FORWARD_TIMEOUT))
            .build(),
    );
    agent
        .get(callback.as_str())
        .call()
        .is_ok_and(|response| response.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://accounts.google.com/o/oauth2/v2/auth?client_id=app.apps.googleusercontent.com&redirect_uri=http%3A%2F%2F127.0.0.1%3A41234%2F&response_type=code&scope=openid&state=s123";

    fn pending() -> Authorization {
        authorization(LINK).unwrap()
    }

    fn answer(response: &str) -> Option<String> {
        let pending = pending();
        callback(&pending.redirect, &pending.state, response).map(String::from)
    }

    #[test]
    fn the_link_is_googles_page_sending_back_to_this_machine() {
        let found = pending();
        assert_eq!(found.redirect.as_str(), "http://127.0.0.1:41234/");
        assert_eq!(found.state, "s123");
        for forged in [
            LINK.replace("/o/oauth2/v2/auth", "/o/oauth2/auth"),
            LINK.replace("accounts.google.com", "accounts.google.com.example.com"),
            LINK.replace("https://", "http://"),
            LINK.replace("127.0.0.1", "localhost"),
            LINK.replace("127.0.0.1%3A41234", "127.0.0.1%3A80"),
            LINK.replace("127.0.0.1%3A41234", "127.0.0.1%3A041234"),
            LINK.replace("%3A41234%2F", "%3A41234%2Fpath"),
            LINK.replace("response_type=code", "response_type=token"),
            LINK.replace("state=s123", "state="),
            format!("{LINK}&state=s456"),
            format!("{LINK}#more"),
            format!("{LINK} more"),
        ] {
            assert_eq!(authorization(&forged), None, "{forged}");
        }
    }

    #[test]
    fn the_link_is_read_from_what_agy_printed_or_hoshis_browser_wrote() {
        assert_eq!(
            link_in_output(&format!("{PRINTED_LINK}{LINK}\r\n")).as_deref(),
            Some(LINK)
        );
        assert_eq!(
            link_in_output(&format!(
                "__HOSHI_SIGN_IN_LINK__{}\n",
                serde_json::Value::String(LINK.into())
            ))
            .as_deref(),
            Some(LINK)
        );
        assert_eq!(link_in_output(LINK), None);
        assert_eq!(printed_link(&format!("Log: {PRINTED_LINK}{LINK}")), None);
    }

    #[test]
    fn only_an_answer_to_this_sign_in_reaches_agy() {
        let back = "http://127.0.0.1:41234/?state=s123&code=4/0Ab&scope=openid";
        assert_eq!(answer(&format!(" {back} ")).as_deref(), Some(back));
        assert!(answer("http://127.0.0.1:41234/?state=s123&error=access_denied").is_some());
        assert!(
            answer("http://127.0.0.1:41234/?state=s123&code=4/0Ab&iss=https://accounts.google.com")
                .is_some()
        );
        for forged in [
            "http://127.0.0.1:41234/?state=other&code=4/0Ab",
            "http://127.0.0.1:41234/?code=4/0Ab",
            "http://127.0.0.1:41234/?state=s123&state=s123&code=4/0Ab",
            "http://127.0.0.1:41234/?state=s123",
            "http://127.0.0.1:41234/?state=s123&code=",
            "http://127.0.0.1:41234/?state=s123&code=a&code=b",
            "http://127.0.0.1:41234/?state=s123&code=a&error=b",
            "http://127.0.0.1:41234/?state=s123&code=a&iss=https://example.com",
            "http://127.0.0.1:41235/?state=s123&code=4/0Ab",
            "http://localhost:41234/?state=s123&code=4/0Ab",
            "https://127.0.0.1:41234/?state=s123&code=4/0Ab",
            "http://127.0.0.1:41234/other?state=s123&code=4/0Ab",
            "http://user@127.0.0.1:41234/?state=s123&code=4/0Ab",
            "http://127.0.0.1:41234/?state=s123&code=4/0Ab#more",
            "4/0Ab",
        ] {
            assert_eq!(answer(forged), None, "{forged}");
        }
    }

    #[test]
    fn a_callback_reaches_the_page_agy_serves() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let served = thread::spawn(move || {
            let request = server.recv().unwrap();
            let url = request.url().to_owned();
            request.respond(tiny_http::Response::empty(200)).unwrap();
            url
        });
        let callback =
            Url::parse(&format!("http://127.0.0.1:{port}/?state=s123&code=4%2F0Ab")).unwrap();

        assert!(forward(&callback));
        assert_eq!(served.join().unwrap(), "/?state=s123&code=4%2F0Ab");
        assert!(!forward(&callback), "nothing serves the page any more");
    }
}
