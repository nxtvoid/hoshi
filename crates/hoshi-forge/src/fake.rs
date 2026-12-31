//! A local stand-in for a forge's API: answers each `METHOD /path` it knows, 404 to the
//! rest, and keeps what was asked. GraphQL requests all share a path, so an answer can also
//! name a word of the body: `POST /graphql mergePullRequest`. The text of a 202 or 3xx answer is
//! its `Location`.

use crate::RepositoryRef;
use crate::bitbucket::{Bitbucket, BitbucketCredentials};
use crate::github::GitHub;
use crate::jira::{Jira, JiraCredentials};
use hoshi_core::ForgeKind;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

type Answers = Arc<Mutex<HashMap<String, (u16, String)>>>;
type Requests = Arc<Mutex<Vec<(String, String)>>>;

pub struct FakeApi {
    pub url: String,
    answers: Answers,
    first: Answers,
    requests: Requests,
}

pub fn repository() -> RepositoryRef {
    RepositoryRef {
        forge: ForgeKind::Bitbucket,
        host: "bitbucket.org".into(),
        owner: "acme".into(),
        name: "shop".into(),
    }
}

impl FakeApi {
    pub fn start<'a>(answers: impl IntoIterator<Item = (&'a str, u16, &'a str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            answers: Answers::default(),
            first: Answers::default(),
            requests: Requests::default(),
        };
        for (request, status, body) in answers {
            api.answer(request, status, body);
        }
        let (answers, requests) = (api.answers.clone(), api.requests.clone());
        let first = api.first.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &first, &answers, &requests);
            }
        });
        api
    }

    /// What `request` answers from now on.
    pub fn answer(&self, request: &str, status: u16, body: &str) {
        self.answers
            .lock()
            .unwrap()
            .insert(request.to_owned(), (status, body.to_owned()));
    }

    /// What `request` answers the next time only.
    pub fn answer_once(&self, request: &str, status: u16, body: &str) {
        self.first
            .lock()
            .unwrap()
            .insert(request.to_owned(), (status, body.to_owned()));
    }

    /// Each request made so far, with its body.
    pub fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }

    pub fn bitbucket(&self) -> Bitbucket {
        let mut bitbucket = Bitbucket::with_credentials(BitbucketCredentials {
            email: "ana@example.com".into(),
            token: "token".into(),
        });
        bitbucket.api = self.url.clone();
        bitbucket
    }

    pub fn jira(&self) -> Jira {
        let mut jira = Jira::new(|| JiraCredentials::new("acme", "ana@example.com", "token"));
        jira.api = Some(self.url.clone());
        jira
    }

    pub fn github(&self) -> GitHub {
        let mut github = GitHub::new(|| Some("token".into()));
        github.api = self.url.clone();
        github
    }
}

fn serve(mut stream: TcpStream, first: &Answers, answers: &Answers, requests: &Requests) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    // A hoshi running on this machine looks for servers in every open port.
    if line.trim_end().ends_with("HTTP/9.9") {
        return;
    }
    let request = line
        .rsplit_once(' ')
        .map_or(line.as_str(), |(request, _)| request)
        .to_owned();
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    let (status, text) = {
        let named = |answers: &HashMap<String, (u16, String)>| {
            let by_word = || {
                answers.keys().find(|asked| {
                    let word = asked.strip_prefix(&request);
                    word.and_then(|word| word.strip_prefix(' '))
                        .is_some_and(|word| body.contains(word))
                })
            };
            let asked = answers.get_key_value(&request).map(|(asked, _)| asked);
            asked.or_else(by_word).cloned()
        };
        let mut first = first.lock().unwrap();
        let answers = answers.lock().unwrap();
        named(&first)
            .and_then(|asked| first.remove(&asked))
            .or_else(|| answers.get(&named(&answers)?).cloned())
            .unwrap_or((404, "{}".into()))
    };
    requests.lock().unwrap().push((request, body));
    let (location, text) = match status {
        202 | 300..=399 => (format!("Location: {text}\r\n"), String::new()),
        _ => (String::new(), text),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}
