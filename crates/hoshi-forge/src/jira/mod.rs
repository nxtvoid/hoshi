//! Jira Cloud through its REST API, with an Atlassian account's email and API token.

mod adf;
mod model;

use crate::ForgeError;
use adf::ATTACHMENT_SCHEME;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hoshi_core::{
    Issue, IssueAction, IssueAttachment, IssueComment, IssueDetail, IssuePermissions, IssuePerson,
    NewIssue, TrackerAccount,
};
use model::{RawComments, RawIssue, RawKind, RawUser};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where a token with its own scopes is taken, instead of at the site.
const GATEWAY: &str = "https://api.atlassian.com/ex/jira";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ICON_BYTES: u64 = 256 * 1024;
const DEFAULT_RETRY_SECS: u64 = 60;
const PAGE: usize = 50;
/// Pages of projects read: a site with more has them found by search only.
const PROJECT_PAGES: usize = 20;
const PROJECTS_FRESH_FOR: Duration = Duration::from_secs(10 * 60);
const FIELDS: &str = "summary,status,issuetype,priority,project,assignee,updated";
const MORE_FIELDS: &str = "reporter,labels,parent,subtasks,attachment,description";
/// Pages of comments read back to those already known: 500 comments or more, as each page
/// repeats one of the page before.
const COMMENT_PAGES: usize = 11;
/// Issues Jira ranks at once.
const RANKED_AT_ONCE: usize = 50;
const RANK_SCOPE: &str = "write:issue:jira-software";
/// What a token with scopes needs.
pub const JIRA_SCOPES: [&str; 3] = ["read:jira-work", "write:jira-work", "read:jira-user"];
/// What it needs besides for agents to order subtasks.
pub const JIRA_ORDER_SCOPES: [&str; 1] = [RANK_SCOPE];
const SPRINT_FIELD: &str = "com.pyxis.greenhopper.jira:gh-sprint";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraCredentials {
    /// The site's host, such as `acme.atlassian.net`.
    pub site: String,
    pub email: String,
    pub token: String,
    /// The site's id at [`GATEWAY`]; only for a token with scopes.
    #[serde(default)]
    pub cloud_id: Option<String>,
    /// The account's name when it was connected.
    #[serde(default)]
    pub name: String,
}

impl std::fmt::Debug for JiraCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JiraCredentials")
            .field("site", &self.site)
            .finish_non_exhaustive()
    }
}

impl JiraCredentials {
    /// `site` as people give it: `acme`, `acme.atlassian.net` or any page of it. `None` when
    /// it names no site or a value can't go in a header.
    pub fn new(site: &str, email: &str, token: &str) -> Option<Self> {
        let credentials = Self {
            site: site_host(site)?,
            email: email.trim().to_owned(),
            token: token.trim().to_owned(),
            cloud_id: None,
            name: String::new(),
        };
        credentials.is_usable().then_some(credentials)
    }

    pub fn encode(&self) -> String {
        json!(self).to_string()
    }

    pub fn decode(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok().filter(Self::is_usable)
    }

    pub fn account(&self) -> TrackerAccount {
        TrackerAccount {
            site: self.site.clone(),
            name: self.name.clone(),
        }
    }

    fn is_usable(&self) -> bool {
        let safe = |value: &str| {
            !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        };
        safe(&self.email) && safe(&self.token) && site_host(&self.site).as_ref() == Some(&self.site)
    }
}

/// The host alone, as the token goes to it: never over plain HTTP, never to another port.
fn site_host(site: &str) -> Option<String> {
    let site = site.trim();
    let rest = match site.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => rest,
        Some(_) => return None,
        None => site,
    };
    let host = rest.split(['/', '?', '#']).next()?.to_lowercase();
    let host = if host.contains('.') {
        host
    } else {
        format!("{host}.atlassian.net")
    };
    let labelled = host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    let is_address = host
        .rsplit('.')
        .next()
        .is_some_and(|last| last.bytes().all(|byte| byte.is_ascii_digit()));
    (labelled && !is_address).then_some(host)
}

/// The issue a page of a Jira site is about: its host and key.
pub fn parse_issue_url(url: &str) -> Option<(String, String)> {
    let host = site_host(url).filter(|_| url.trim().to_lowercase().starts_with("https://"))?;
    let (_, rest) = url.trim().split_once("://")?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let on_board = query
        .split(['&', '#'])
        .find_map(|pair| pair.strip_prefix("selectedIssue="));
    let mut parts = path.split(['/', '#']).skip(1);
    let browsed = parts
        .find(|part| matches!(*part, "browse" | "issues"))
        .and_then(|_| parts.next());
    let key = on_board.or(browsed)?.to_uppercase();
    is_key(&key).then_some((host, key))
}

pub fn is_key(text: &str) -> bool {
    text.split_once('-').is_some_and(|(project, number)| {
        project.starts_with(|c: char| c.is_ascii_uppercase())
            && project
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && !number.starts_with('0')
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
    })
}

#[derive(Deserialize)]
struct Keyed {
    key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// Where issues live. Its calls ask the network, but for [`Self::account`].
pub trait IssueTracker: Send + Sync {
    /// Who hoshi is connected as; `None` when no one is.
    fn account(&self) -> Option<TrackerAccount>;
    /// One that reads the stored credentials again and knows nothing this one read. This one
    /// ends what it was doing as who it was.
    fn renewed(self: Arc<Self>) -> Arc<dyn IssueTracker>;
    /// The keys of the projects the account sees, to tell an issue's key from other words.
    fn projects(&self) -> Result<Vec<String>, ForgeError>;
    /// The open issues matching `query`, by key, page or words; the account's own, latest
    /// first, without one.
    fn search(&self, query: &str) -> Result<Vec<Issue>, ForgeError>;
    /// The issues of a query in the tracker's own language.
    fn query(&self, query: &str, limit: usize) -> Result<Vec<Issue>, ForgeError>;
    fn issue(&self, key: &str) -> Result<IssueDetail, ForgeError>;
    /// The latest comments of `key`, oldest first, and how many older ones it has. With `known`,
    /// back to one of those, or to the first there is. Doesn't tell internal ones apart.
    fn comments(
        &self,
        key: &str,
        known: Option<&[String]>,
    ) -> Result<(Vec<IssueComment>, u32), ForgeError>;
    /// Whom `key` can be assigned to, by name.
    fn people(&self, key: &str, query: &str) -> Result<Vec<IssuePerson>, ForgeError>;
    fn me(&self) -> Result<IssuePerson, ForgeError>;
    fn act(&self, key: &str, action: &IssueAction) -> Result<(), ForgeError>;
    /// Creates an issue and returns its key and page.
    fn create(&self, issue: &NewIssue) -> Result<(String, String), ForgeError>;
    /// Deletes an issue for good. One with subtasks is refused.
    fn delete(&self, key: &str) -> Result<(), ForgeError>;
    /// A file attached to an issue, up to `limit` bytes.
    fn attachment(&self, id: &str, limit: u64) -> Result<Vec<u8>, ForgeError>;
    /// The picture of a kind of issue, by [`Issue::kind_icon`].
    fn kind_icon(&self, id: &str) -> Result<Vec<u8>, ForgeError>;
}

type CredentialSource = Arc<dyn Fn() -> Option<JiraCredentials> + Send + Sync>;

pub struct Jira {
    /// Takes the place of the site, so tests can answer from a local server.
    pub(crate) api: Option<String>,
    agent: ureq::Agent,
    source: CredentialSource,
    /// `None` until read from `source`. Never those of another account; see [`Self::renewed`].
    credentials: Mutex<Option<Option<JiraCredentials>>>,
    /// The site's field for sprints, which each one numbers its own way.
    sprint_field: Mutex<Option<Option<String>>>,
    projects: Mutex<Option<(Instant, Vec<String>)>>,
    me: Mutex<Option<IssuePerson>>,
    /// What texts call each attachment, by its id; see [`Self::media_id`].
    media: Mutex<HashMap<String, String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn parsed<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, ForgeError> {
    serde_json::from_str(text).map_err(|error| ForgeError::Unexpected(error.to_string()))
}

fn encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

/// A text in Jira's query language.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn internal() -> Value {
    json!([{ "key": "sd.public.comment", "value": { "internal": true } }])
}

fn locked(what: &str) -> ForgeError {
    ForgeError::Rejected(format!(
        "the {what} has mentions, pictures or other formatting that writing it from here would lose: edit it in Jira"
    ))
}

fn comment_id(id: &str) -> Result<&str, ForgeError> {
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(id)
        .ok_or(ForgeError::NotFound)
}

impl Jira {
    pub fn new(source: impl Fn() -> Option<JiraCredentials> + Send + Sync + 'static) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(20)))
            .max_idle_age(Duration::from_secs(90))
            .build()
            .into();
        Self::with(None, agent, Arc::new(source))
    }

    fn with(api: Option<String>, agent: ureq::Agent, source: CredentialSource) -> Self {
        Self {
            api,
            agent,
            source,
            credentials: Mutex::new(None),
            sprint_field: Mutex::new(None),
            projects: Mutex::new(None),
            me: Mutex::new(None),
            media: Mutex::default(),
        }
    }

    fn credentials(&self) -> Result<JiraCredentials, ForgeError> {
        lock(&self.credentials)
            .get_or_insert_with(|| (self.source)())
            .clone()
            .ok_or(ForgeError::Unauthorized)
    }

    /// Jira refused the token, which may have been replaced since it was read.
    fn read_token_again(&self) {
        let stored = (self.source)();
        let mut credentials = lock(&self.credentials);
        if let Some(Some(refused)) = &*credentials {
            let same =
                |now: &JiraCredentials| (&now.site, &now.email) == (&refused.site, &refused.email);
            *credentials = Some(stored.filter(same));
        }
    }

    /// Checks `credentials` with the site and fills in what it says of them. A token with
    /// scopes is refused there and taken at [`GATEWAY`].
    pub fn connect(mut credentials: JiraCredentials) -> Result<JiraCredentials, ForgeError> {
        let trying = credentials.clone();
        let name = match Self::new(move || Some(trying.clone())).myself() {
            Err(ForgeError::Unauthorized) => {
                let cloud_id = Self::new(|| None).cloud_id(&credentials.site)?;
                credentials.cloud_id = Some(cloud_id);
                let trying = credentials.clone();
                Self::new(move || Some(trying.clone())).myself()?
            }
            answer => answer?,
        };
        credentials.name = name;
        Ok(credentials)
    }

    fn cloud_id(&self, site: &str) -> Result<String, ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Tenant {
            cloud_id: String,
        }
        let mut answer = self
            .agent
            .get(&format!("https://{site}/_edge/tenant_info"))
            .call()
            .map_err(|error| ForgeError::Network(error.to_string()))?;
        let text = answer
            .body_mut()
            .read_to_string()
            .map_err(|error| ForgeError::Network(error.to_string()))?;
        let id = parsed::<Tenant>(&text)
            .map_err(|_| ForgeError::Unauthorized)?
            .cloud_id;
        let plain = id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        (plain && !id.is_empty())
            .then_some(id)
            .ok_or(ForgeError::Unauthorized)
    }

    fn myself(&self) -> Result<String, ForgeError> {
        let me: RawUser = self.get("/rest/api/3/myself")?;
        Ok(me.name())
    }

    fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, ForgeError> {
        parsed(&self.request(Method::Get, path, None)?)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<String, ForgeError> {
        let bytes = self.bytes(method, path, body, MAX_BYTES)?;
        String::from_utf8(bytes).map_err(|error| ForgeError::Unexpected(error.to_string()))
    }

    /// Where `path` is and what signs a request there.
    fn address(&self, path: &str) -> Result<(String, String), ForgeError> {
        let credentials = self.credentials()?;
        let root = match (&self.api, &credentials.cloud_id) {
            (Some(api), _) => api.clone(),
            (None, Some(id)) => format!("{GATEWAY}/{id}"),
            (None, None) => format!("https://{}", credentials.site),
        };
        let pair = format!("{}:{}", credentials.email, credentials.token);
        Ok((
            format!("{root}{path}"),
            format!("Basic {}", BASE64.encode(pair)),
        ))
    }

    /// What a text calls an attachment it shows. Jira only says it in the address its
    /// content redirects to: `https://api.media.atlassian.com/file/<id>/binary`.
    fn media_id(&self, attachment: &str) -> Option<String> {
        if let Some(known) = lock(&self.media).get(attachment) {
            return Some(known.clone());
        }
        let path = format!("/rest/api/3/attachment/content/{}", encoded(attachment));
        let (url, authorization) = self.address(&path).ok()?;
        let answer = self
            .agent
            .get(&url)
            .header("Authorization", &authorization)
            .config()
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build()
            .call()
            .ok()?;
        let target = answer.headers().get("location")?.to_str().ok()?;
        let (_, rest) = target.split_once("/file/")?;
        let id = rest.split(['/', '?']).next()?.to_owned();
        lock(&self.media).insert(attachment.to_owned(), id.clone());
        Some(id)
    }

    fn bytes(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        limit: u64,
    ) -> Result<Vec<u8>, ForgeError> {
        let (url, authorization) = self.address(path)?;
        let payload = body.map(Value::to_string).unwrap_or_default();
        let sent = match method {
            Method::Get => self
                .agent
                .get(&url)
                .header("Authorization", &authorization)
                .call(),
            Method::Delete => self
                .agent
                .delete(&url)
                .header("Authorization", &authorization)
                .call(),
            Method::Post | Method::Put => match method {
                Method::Post => self.agent.post(&url),
                _ => self.agent.put(&url),
            }
            .header("Authorization", &authorization)
            .header("Content-Type", "application/json")
            .send(payload.as_str()),
        };
        let mut answer = sent.map_err(|error| ForgeError::Network(error.to_string()))?;
        let status = answer.status().as_u16();
        let retry_after = answer
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()?.trim().parse().ok());
        let bytes = answer
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|error| ForgeError::Network(error.to_string()))?;
        let message = || said(&String::from_utf8_lossy(&bytes), status);
        match status {
            200..=299 => Ok(bytes),
            401 => {
                self.read_token_again();
                Err(ForgeError::Unauthorized)
            }
            403 => Err(ForgeError::Forbidden {
                message: message(),
                scopes: Vec::new(),
            }),
            404 => Err(ForgeError::NotFound),
            409 => Err(ForgeError::Conflict(message())),
            429 => Err(ForgeError::RateLimited {
                retry_after_secs: retry_after.unwrap_or(DEFAULT_RETRY_SECS),
            }),
            400..=499 => Err(ForgeError::Rejected(message())),
            status => Err(ForgeError::Unexpected(format!("HTTP {status}"))),
        }
    }

    /// `None` on a site without boards. A failed read is asked again next time.
    fn sprint_field(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Field {
            id: String,
            schema: Option<Schema>,
        }
        #[derive(Deserialize)]
        struct Schema {
            custom: Option<String>,
        }
        if let Some(known) = &*lock(&self.sprint_field) {
            return known.clone();
        }
        let fields: Vec<Field> = self.get("/rest/api/3/field").ok()?;
        let found = fields
            .into_iter()
            .find(|field| {
                let custom = field
                    .schema
                    .as_ref()
                    .and_then(|each| each.custom.as_deref());
                custom == Some(SPRINT_FIELD)
            })
            .map(|field| field.id);
        *lock(&self.sprint_field) = Some(found.clone());
        found
    }

    fn permissions(&self, key: &str) -> Result<IssuePermissions, ForgeError> {
        #[derive(Deserialize)]
        struct Answer {
            permissions: HashMap<String, Permission>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Permission {
            have_permission: bool,
        }
        let answer: Answer = self.get(&format!(
            "/rest/api/3/mypermissions?issueKey={key}&permissions=ADD_COMMENTS,EDIT_ISSUES,ASSIGN_ISSUES,EDIT_OWN_COMMENTS,EDIT_ALL_COMMENTS,DELETE_OWN_COMMENTS,DELETE_ALL_COMMENTS"
        ))?;
        let has = |name: &str| {
            answer
                .permissions
                .get(name)
                .is_some_and(|permission| permission.have_permission)
        };
        Ok(IssuePermissions {
            comment: has("ADD_COMMENTS"),
            edit: has("EDIT_ISSUES"),
            assign: has("ASSIGN_ISSUES"),
            edit_comments: has("EDIT_OWN_COMMENTS") || has("EDIT_ALL_COMMENTS"),
            delete_comments: has("DELETE_OWN_COMMENTS") || has("DELETE_ALL_COMMENTS"),
        })
    }

    /// How far above an ordinary issue `key` stands: 1 for an epic, -1 for a subtask.
    fn level(&self, key: &str) -> Result<i32, ForgeError> {
        #[derive(Deserialize)]
        struct Raw {
            fields: Fields,
        }
        #[derive(Deserialize)]
        struct Fields {
            issuetype: RawKind,
        }
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let raw: Raw = self.get(&format!("/rest/api/3/issue/{key}?fields=issuetype"))?;
        Ok(raw.fields.issuetype.level())
    }

    fn latest_comments(&self, key: &str) -> Result<RawComments, ForgeError> {
        self.get(&format!(
            "/rest/api/3/issue/{key}/comment?orderBy=-created&maxResults={PAGE}"
        ))
    }

    fn comments_before(&self, key: &str, start: usize) -> Result<RawComments, ForgeError> {
        self.get(&format!(
            "/rest/api/3/issue/{key}/comment?orderBy=-created&maxResults={PAGE}&startAt={start}"
        ))
    }

    /// The keys of the subtasks of `key` as Jira ranks them. `ids` are those a search could
    /// not know of yet.
    fn ranked_subtasks(&self, key: &str, ids: &[&str]) -> Result<Vec<String>, ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Found {
            issues: Vec<Keyed>,
            next_page_token: Option<String>,
        }
        let expected = ids.len();
        let ids: Vec<u64> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        let mut body = json!({
            "jql": format!("parent = {key} ORDER BY Rank ASC"),
            "maxResults": 100,
            "fields": ["summary"],
            "reconcileIssues": &ids[..ids.len().min(RANKED_AT_ONCE)],
        });
        let mut keys = Vec::new();
        loop {
            let text = self.request(Method::Post, "/rest/api/3/search/jql", Some(&body))?;
            let found: Found = parsed(&text)?;
            let read = found.issues.len();
            keys.extend(found.issues.into_iter().map(|each| each.key));
            match found.next_page_token {
                Some(token) if read > 0 && keys.len() < expected => {
                    body["nextPageToken"] = json!(token);
                }
                _ => return Ok(keys),
            }
        }
    }

    /// Ranks the subtasks of `key` as `order` has them: each one after the one before it.
    fn order_subtasks(&self, key: &str, order: &[String]) -> Result<(), ForgeError> {
        #[derive(Deserialize)]
        struct Raw {
            fields: Fields,
        }
        #[derive(Deserialize)]
        struct Fields {
            #[serde(default)]
            subtasks: Option<Vec<Keyed>>,
        }
        let raw: Raw = self.get(&format!("/rest/api/3/issue/{key}?fields=subtasks"))?;
        let has: Vec<String> = raw
            .fields
            .subtasks
            .unwrap_or_default()
            .into_iter()
            .map(|each| each.key)
            .collect();
        let whole = has.len() == order.len() && has.iter().all(|key| order.contains(key));
        let Some((first, rest)) = order.split_first().filter(|_| whole) else {
            return Err(ForgeError::Rejected(format!(
                "the order must have each subtask of {key} once: {}",
                match has.is_empty() {
                    true => "it has none".to_owned(),
                    false => has.join(", "),
                }
            )));
        };
        let mut after = first;
        for (index, some) in rest.chunks(RANKED_AT_ONCE).enumerate() {
            self.rank(some, after).map_err(|error| match index {
                0 => error,
                _ => ForgeError::Rejected(format!(
                    "only the first {} subtasks were ordered, read them again before going on: {error}",
                    index * RANKED_AT_ONCE + 1
                )),
            })?;
            after = &some[some.len() - 1];
        }
        Ok(())
    }

    fn rank(&self, issues: &[String], after: &str) -> Result<(), ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Answer {
            entries: Vec<Entry>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Entry {
            #[serde(default)]
            issue_key: String,
            status: u16,
            #[serde(default)]
            errors: Vec<String>,
        }
        let body = json!({ "issues": issues, "rankAfterIssue": after });
        let has_scopes = self.credentials()?.cloud_id.is_some();
        let answer = self.request(Method::Put, "/rest/agile/1.0/issue/rank", Some(&body));
        let text = answer.map_err(|error| match error {
            // The issue was just read, so what is missing is what ranks it.
            ForgeError::NotFound => ForgeError::Rejected(
                "Jira found nothing to rank: the site doesn't rank issues, or a subtask is gone"
                    .into(),
            ),
            ForgeError::Unauthorized if has_scopes => ForgeError::Forbidden {
                message: format!("the API token lacks the scope {RANK_SCOPE}"),
                scopes: vec![RANK_SCOPE.into()],
            },
            error => error,
        })?;
        if text.trim().is_empty() {
            return Ok(());
        }
        let refused: Vec<String> = parsed::<Answer>(&text)?
            .entries
            .into_iter()
            .filter(|entry| !(200..300).contains(&entry.status))
            .map(|entry| match entry.errors.is_empty() {
                true => format!("{}: HTTP {}", entry.issue_key, entry.status),
                false => format!("{}: {}", entry.issue_key, entry.errors.join(" ")),
            })
            .collect();
        match refused.is_empty() {
            true => Ok(()),
            false => Err(ForgeError::Rejected(format!(
                "not every subtask moved. {}",
                refused.join("; ")
            ))),
        }
    }

    fn has_customer(&self, key: &str) -> Result<bool, ForgeError> {
        let raw: RawIssue = self.get(&format!("/rest/api/3/issue/{key}?fields={FIELDS}"))?;
        Ok(raw.has_customer())
    }

    fn description_locked(&self, key: &str) -> Result<bool, ForgeError> {
        let raw: Value = self.get(&format!("/rest/api/3/issue/{key}?fields=description"))?;
        Ok(adf::is_lossy(&raw["fields"]["description"]))
    }

    /// What a comment is written over with. An internal note says so again, or the customer
    /// could come to read it.
    fn rewritten(&self, path: &str, body: &str) -> Result<Value, ForgeError> {
        let now: Value = self.get(path)?;
        if adf::is_lossy(&now["body"]) {
            return Err(locked("comment"));
        }
        let mut comment = json!({ "body": adf::from_markdown(body) });
        if now["jsdPublic"] == json!(false) {
            comment["properties"] = internal();
        }
        Ok(comment)
    }
}

impl IssueTracker for Jira {
    fn account(&self) -> Option<TrackerAccount> {
        self.credentials().ok().map(|each| each.account())
    }

    fn renewed(self: Arc<Self>) -> Arc<dyn IssueTracker> {
        Arc::new(Self::with(
            self.api.clone(),
            self.agent.clone(),
            self.source.clone(),
        ))
    }

    fn projects(&self) -> Result<Vec<String>, ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            values: Vec<Project>,
            #[serde(default)]
            is_last: bool,
        }
        #[derive(Deserialize)]
        struct Project {
            key: String,
        }
        if let Some((read_at, projects)) = &*lock(&self.projects)
            && read_at.elapsed() < PROJECTS_FRESH_FOR
        {
            return Ok(projects.clone());
        }
        let mut projects = Vec::new();
        for page in 0..PROJECT_PAGES {
            let start = page * PAGE;
            let read: Page = self.get(&format!(
                "/rest/api/3/project/search?startAt={start}&maxResults={PAGE}"
            ))?;
            let done = read.is_last || read.values.is_empty();
            projects.extend(read.values.into_iter().map(|project| project.key));
            if done {
                break;
            }
        }
        *lock(&self.projects) = Some((Instant::now(), projects.clone()));
        Ok(projects)
    }

    fn search(&self, query: &str) -> Result<Vec<Issue>, ForgeError> {
        let query = query.trim();
        let site = self.credentials()?.site;
        let key = match parse_issue_url(query) {
            Some((host, _)) if host != site => return Ok(Vec::new()),
            Some((_, key)) => Some(key),
            None => Some(query.to_uppercase()).filter(|key| is_key(key)),
        };
        if let Some(key) = key {
            let raw = self.get::<RawIssue>(&format!("/rest/api/3/issue/{key}?fields={FIELDS}"));
            return match raw {
                Ok(raw) => Ok(vec![raw.issue(&site)]),
                Err(ForgeError::NotFound) => Ok(Vec::new()),
                Err(error) => Err(error),
            };
        }
        let jql = if query.is_empty() {
            "assignee = currentUser() AND statusCategory != Done ORDER BY updated DESC".to_owned()
        } else {
            // Each word may still be being typed.
            let words: String = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .map(|word| format!("summary ~ {} AND ", quoted(&format!("{word}*"))))
                .collect();
            if words.is_empty() {
                return Ok(Vec::new());
            }
            format!("{words}statusCategory != Done ORDER BY updated DESC")
        };
        self.query(&jql, 20)
    }

    fn query(&self, jql: &str, limit: usize) -> Result<Vec<Issue>, ForgeError> {
        #[derive(Deserialize)]
        struct Found {
            issues: Vec<RawIssue>,
        }
        let site = self.credentials()?.site;
        let body = json!({
            "jql": jql,
            "maxResults": limit,
            "fields": FIELDS.split(',').collect::<Vec<_>>(),
        });
        let text = self.request(Method::Post, "/rest/api/3/search/jql", Some(&body))?;
        let found: Found = parsed(&text)?;
        Ok(found
            .issues
            .into_iter()
            .map(|raw| raw.issue(&site))
            .collect())
    }

    fn issue(&self, key: &str) -> Result<IssueDetail, ForgeError> {
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let site = self.credentials()?.site;
        let sprint = self.sprint_field();
        let (raw, comments, allowed, me) = std::thread::scope(|scope| {
            let comments = scope.spawn(|| self.latest_comments(key));
            let allowed = scope.spawn(|| self.permissions(key));
            let me = scope.spawn(|| self.me().ok());
            let sprint = sprint.as_deref().map(|id| format!(",{id}"));
            let raw = self.get::<RawIssue>(&format!(
                "/rest/api/3/issue/{key}?fields={FIELDS},{MORE_FIELDS}{}&expand=transitions",
                sprint.unwrap_or_default()
            ));
            let panicked = || ForgeError::Unexpected("a read panicked".into());
            (
                raw,
                comments.join().unwrap_or_else(|_| Err(panicked())),
                allowed.join().unwrap_or_else(|_| Err(panicked())),
                me.join().ok().flatten(),
            )
        });
        // Reading what is allowed can fail on its own; Jira still refuses what isn't.
        let allowed = allowed.unwrap_or(IssuePermissions {
            comment: true,
            edit: true,
            assign: true,
            edit_comments: true,
            delete_comments: true,
        });
        let (mut raw, mut comments) = (raw?, comments?);
        raw.name_pictures(&mut comments, |id| self.media_id(id));
        let subtasks = raw.subtask_ids();
        let order = match subtasks.len() {
            0 | 1 => None,
            _ => Some(self.ranked_subtasks(key, &subtasks).unwrap_or_default()),
        };
        if let Some(order) = &order {
            raw.order_subtasks(order);
        }
        let me = me.as_ref().map(|me| me.id.as_str());
        let mut detail = raw.detail(&site, comments, sprint.as_deref(), allowed, me);
        detail.subtasks_unranked = order.is_some_and(|order| {
            let mut subtasks = detail.subtasks.iter();
            !subtasks.all(|each| order.contains(&each.key))
        });
        Ok(detail)
    }

    fn comments(
        &self,
        key: &str,
        known: Option<&[String]>,
    ) -> Result<(Vec<IssueComment>, u32), ForgeError> {
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let me = self.me()?;
        let mut comments = self.latest_comments(key)?;
        for _ in 1..COMMENT_PAGES {
            let reached = known.is_none_or(|known| comments.has_any(known));
            if reached || comments.older() == 0 {
                break;
            }
            let read = comments.len();
            let page = self.comments_before(key, read.saturating_sub(1))?;
            // Each page starts with the last one read: without it, some were deleted meanwhile
            // and the page skipped others.
            let follows = comments
                .oldest()
                .is_some_and(|oldest| page.has_any(&[oldest.to_owned()]));
            if !follows {
                return Err(ForgeError::Unexpected(
                    "the comments changed while they were read".into(),
                ));
            }
            comments.extend(page);
            if comments.len() == read {
                break;
            }
        }
        let older = comments.older();
        Ok((comments.read(false, Some(&me.id)), older))
    }

    fn people(&self, key: &str, query: &str) -> Result<Vec<IssuePerson>, ForgeError> {
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let users: Vec<RawUser> = self.get(&format!(
            "/rest/api/3/user/assignable/search?issueKey={key}&maxResults=20&query={}",
            encoded(query.trim())
        ))?;
        Ok(users.into_iter().map(RawUser::person).collect())
    }

    fn me(&self) -> Result<IssuePerson, ForgeError> {
        if let Some(me) = &*lock(&self.me) {
            return Ok(me.clone());
        }
        let me = self.get::<RawUser>("/rest/api/3/myself")?.person();
        *lock(&self.me) = Some(me.clone());
        Ok(me)
    }

    fn act(&self, key: &str, action: &IssueAction) -> Result<(), ForgeError> {
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let path = format!("/rest/api/3/issue/{key}");
        let (method, path, body) = match action {
            IssueAction::Comment {
                body,
                to_customer,
                reply_to,
            } => {
                let mut comment = json!({ "body": adf::from_markdown(body) });
                let has_customer =
                    (!to_customer || reply_to.is_some()) && self.has_customer(key)?;
                if let Some(id) = reply_to {
                    if has_customer {
                        return Err(ForgeError::Rejected(
                            "comments on a service request don't take replies: comment on its own"
                                .into(),
                        ));
                    }
                    let id: u64 = id.parse().map_err(|_| ForgeError::NotFound)?;
                    comment["parentId"] = json!(id);
                }
                // Without this, a comment on a customer's request answers them.
                if !to_customer && has_customer {
                    comment["properties"] = internal();
                }
                (Method::Post, format!("{path}/comment"), comment)
            }
            IssueAction::EditComment { id, body } => {
                let path = format!("{path}/comment/{}", comment_id(id)?);
                let comment = self.rewritten(&path, body)?;
                (Method::Put, path, comment)
            }
            IssueAction::DeleteComment { id } => {
                let path = format!("{path}/comment/{}", comment_id(id)?);
                return self.request(Method::Delete, &path, None).map(drop);
            }
            IssueAction::OrderSubtasks { subtasks } => return self.order_subtasks(key, subtasks),
            IssueAction::Move { id } => (
                Method::Post,
                format!("{path}/transitions"),
                json!({ "transition": { "id": id } }),
            ),
            IssueAction::Assign { person } => (
                Method::Put,
                format!("{path}/assignee"),
                json!({ "accountId": person }),
            ),
            IssueAction::Edit { title, description } => {
                let mut fields = json!({});
                if let Some(title) = title {
                    fields["summary"] = json!(title);
                }
                if let Some(description) = description {
                    if self.description_locked(key)? {
                        return Err(locked("description"));
                    }
                    fields["description"] = adf::from_markdown(description);
                }
                (Method::Put, path, json!({ "fields": fields }))
            }
        };
        self.request(method, &path, Some(&body)).map(drop)
    }

    fn create(&self, issue: &NewIssue) -> Result<(String, String), ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Kinds {
            issue_types: Vec<RawKind>,
        }
        #[derive(Deserialize)]
        struct Created {
            key: String,
        }
        let site = self.credentials()?.site;
        let project = issue.project.trim().to_uppercase();
        let kinds: Kinds = self.get(&format!(
            "/rest/api/3/issue/createmeta/{}/issuetypes?maxResults=100",
            encoded(&project)
        ))?;
        let kinds = kinds.issue_types;
        let parent = issue
            .parent
            .as_ref()
            .map(|parent| parent.trim().to_uppercase());
        let kind = match &issue.kind {
            Some(name) => RawKind::named(&kinds, name.trim()),
            None => {
                let level = match &parent {
                    Some(parent) => self.level(parent)? - 1,
                    None => 0,
                };
                RawKind::usual_at(&kinds, level)
            }
        };
        let Some(kind) = kind else {
            let names: Vec<&str> = kinds.iter().map(|kind| kind.name.as_str()).collect();
            return Err(ForgeError::Rejected(format!(
                "{project} has no such kind of issue, only {}",
                names.join(", ")
            )));
        };
        let mut fields = json!({
            "project": { "key": project },
            "issuetype": { "id": kind.id },
            "summary": issue.title,
        });
        if !issue.description.trim().is_empty() {
            fields["description"] = adf::from_markdown(&issue.description);
        }
        if let Some(parent) = &parent {
            fields["parent"] = json!({ "key": parent });
        }
        let body = json!({ "fields": fields });
        let text = self.request(Method::Post, "/rest/api/3/issue", Some(&body))?;
        let key = parsed::<Created>(&text)?.key;
        let url = format!("https://{site}/browse/{key}");
        Ok((key, url))
    }

    fn delete(&self, key: &str) -> Result<(), ForgeError> {
        if !is_key(key) {
            return Err(ForgeError::NotFound);
        }
        let path = format!("/rest/api/3/issue/{key}?deleteSubtasks=false");
        self.request(Method::Delete, &path, None).map(drop)
    }

    fn attachment(&self, id: &str, limit: u64) -> Result<Vec<u8>, ForgeError> {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ForgeError::NotFound);
        }
        let path = format!("/rest/api/3/attachment/content/{id}?redirect=false");
        self.bytes(Method::Get, &path, None, limit)
    }

    fn kind_icon(&self, id: &str) -> Result<Vec<u8>, ForgeError> {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ForgeError::NotFound);
        }
        let path =
            format!("/rest/api/2/universal_avatar/view/type/issuetype/avatar/{id}?size=medium");
        self.bytes(Method::Get, &path, None, MAX_ICON_BYTES)
    }
}

/// `text` with each picture that is one of `attachments` pointing where `place` says, and the
/// rest as their names.
pub fn place_pictures(
    text: &str,
    attachments: &[IssueAttachment],
    place: impl Fn(&IssueAttachment) -> Option<String>,
) -> String {
    let mut placed = String::with_capacity(text.len());
    let mut rest = text;
    let opening = format!("]({ATTACHMENT_SCHEME}");
    while let Some(at) = rest.find(&opening) {
        let after = &rest[at + opening.len()..];
        // A link someone wrote, or the end of another picture's, isn't one of ours.
        let picture = rest[..at]
            .rfind("![")
            .filter(|start| !rest[*start..at].contains("](") && !rest[*start..at].contains('\n'))
            .zip(after.find(')'));
        let Some((start, end)) = picture else {
            let (said, left) = rest.split_at(at + opening.len());
            placed.push_str(said);
            rest = left;
            continue;
        };
        let label = &rest[start + 2..at];
        let target = attachments
            .iter()
            .find(|attachment| encoded_name(&attachment.name) == after[..end])
            .and_then(&place);
        placed.push_str(&rest[..start]);
        match target {
            Some(target) => placed.push_str(&format!("![{label}]({target})")),
            None => placed.push_str(&format!("_{label}_")),
        }
        rest = &after[end + 1..];
    }
    placed.push_str(rest);
    placed
}

fn encoded_name(name: &str) -> String {
    encoded(name).replace('~', "%7E")
}

/// Jira's own words for a refusal, written for people.
fn said(text: &str, status: u16) -> String {
    let answer: Value = serde_json::from_str(text).unwrap_or_default();
    let general = answer["errorMessages"].as_array().into_iter().flatten();
    let by_field = answer["errors"].as_object().into_iter().flatten();
    let said: Vec<String> = general
        .filter_map(|message| message.as_str().map(str::to_owned))
        .chain(by_field.filter_map(|(field, message)| {
            message
                .as_str()
                .map(|message| format!("{field}: {message}"))
        }))
        .chain(answer["message"].as_str().map(str::to_owned))
        .filter(|message| !message.trim().is_empty())
        .collect();
    if said.is_empty() {
        format!("HTTP {status}")
    } else {
        said.join("; ")
    }
}

#[cfg(test)]
mod tests;
