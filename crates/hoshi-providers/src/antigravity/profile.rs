//! hoshi's own Antigravity profile: the folder `agy` keeps its sign-in, settings and
//! conversations in, apart from the user's `~/.gemini`.

use crate::process::hide_console;
use hoshi_core::AntigravitySignInMethod;
use serde_json::json;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// What `agy` reads from the environment that would sign it in as someone else, point it at
/// another profile or change how it runs. Compared without case, as Windows does.
const REMOVED_ENVIRONMENT: [&str; 16] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
];

/// Where `agy` keeps its data, beneath the profile.
const APP_DATA_DIR: &str = "antigravity-acp";
const SIGN_IN_FILES: [&str; 2] = ["antigravity-oauth-token", "acp_token.json"];
/// Names the method hoshi last signed in with over ACP, whose sign-in `agy` may keep where
/// the profile can't see it.
const SIGNED_IN_WITH: &str = "hoshi-signed-in-with";
/// Where the browser hoshi gives `agy` writes the sign-in page's address.
const SIGN_IN_LINK: &str = "sign-in-link";
/// What `SSH_CONNECTION` says when hoshi sets it, so `agy` keeps a personal sign-in in the
/// profile's files.
const LOCAL_SSH_CONNECTION: &str = "127.0.0.1 0 127.0.0.1 0";
/// The home `agy usage` runs in, beneath the profile: it reads the sign-in from there.
const USAGE_HOME: &str = "usage-home";
const MAX_PLAN_BYTES: u64 = 1024 * 1024;
/// Where Linux distributions keep their CA bundle, for the Python `agy` bundles, which looks
/// where some of them keep none.
const CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-bundle.crt",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

static PREPARING: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Profile {
    dir: PathBuf,
    access: Access,
}

/// How `agy` reaches Gemini, and the Google Cloud project it bills when the method uses one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Access {
    pub method: AntigravitySignInMethod,
    pub gcp_project: Option<String>,
    pub gcp_location: Option<String>,
}

impl Access {
    /// The project and its region, when both are given.
    pub(super) fn gcp(&self) -> Option<(&str, &str)> {
        given(&self.gcp_project).zip(given(&self.gcp_location))
    }

    /// The id `agy` names the method by.
    pub(super) fn id(&self) -> &'static str {
        match self.method {
            AntigravitySignInMethod::GoogleAccount => "oauth-personal",
            AntigravitySignInMethod::GeminiEnterprise => "oauth-business",
            AntigravitySignInMethod::GeminiApiKey => "gemini-api-key",
            AntigravitySignInMethod::AgentPlatform => "agent-platform",
        }
    }

    /// The profile's `settings.json`: the method, and the project when the method uses one.
    /// Never a credential.
    fn settings(&self) -> String {
        let mut settings = json!({ "auth": { "type": self.id() } });
        if self.method.uses_gcp_project() {
            let mut gcp = serde_json::Map::new();
            if let Some(project) = given(&self.gcp_project) {
                gcp.insert("project".into(), project.into());
            }
            if let Some(location) = given(&self.gcp_location) {
                gcp.insert("location".into(), location.into());
            }
            if !gcp.is_empty() {
                settings["gcp"] = gcp.into();
            }
        }
        format!("{settings}\n")
    }

    /// The variable that hands `agy` the API key, for the methods that read one.
    fn key_variable(&self) -> Option<&'static str> {
        match self.method {
            AntigravitySignInMethod::GeminiApiKey => Some("GEMINI_API_KEY"),
            AntigravitySignInMethod::AgentPlatform => Some("GOOGLE_API_KEY"),
            _ => None,
        }
    }
}

fn given(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

impl Profile {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            access: Access::default(),
        }
    }

    pub(super) fn with_access(mut self, access: Access) -> Self {
        self.access = access;
        self
    }

    pub(super) fn access(&self) -> &Access {
        &self.access
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.join(APP_DATA_DIR)
    }

    fn usage_sign_in(&self) -> PathBuf {
        self.dir
            .join(USAGE_HOME)
            .join(".gemini")
            .join("antigravity-cli")
            .join(SIGN_IN_FILES[0])
    }

    /// `agy usage --json` on a copy of the profile's Google sign-in, made each time so it reads
    /// the account signed in now. `None` without a sign-in to copy.
    pub(super) fn usage_command(&self, binary: &Path) -> Option<Command> {
        let copy = self.usage_sign_in();
        let home = self.dir.join(USAGE_HOME);
        std::fs::create_dir_all(copy.parent()?).ok()?;
        keep_private(&home).ok()?;
        if std::fs::copy(self.data_dir().join(SIGN_IN_FILES[0]), &copy).is_err() {
            self.forget_usage_sign_in();
            return None;
        }
        keep_private(&copy).ok()?;
        let mut command = Command::new(binary);
        command
            .args(["usage", "--json"])
            .current_dir(&home)
            .env_clear()
            .envs(environment(std::env::vars_os()));
        crate::updater::with_search_path(&mut command);
        with_ca_bundle(&mut command);
        command
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        if std::env::var_os("SSH_CONNECTION").is_none() {
            command.env("SSH_CONNECTION", LOCAL_SSH_CONNECTION);
        }
        hide_console(&mut command);
        Some(command)
    }

    /// Removes the copy of the sign-in `agy usage` read, as signing out does.
    pub(super) fn forget_usage_sign_in(&self) {
        let _ = std::fs::remove_file(self.usage_sign_in());
    }

    /// Whether `agy` holds a personal Google sign-in here, under the name its release keeps
    /// it, for that method, or hoshi signed the profile's method in itself.
    pub(super) fn signed_in(&self) -> bool {
        let personal = self.access.method == AntigravitySignInMethod::GoogleAccount
            && SIGN_IN_FILES
                .iter()
                .any(|name| self.data_dir().join(name).is_file());
        personal
            || std::fs::read_to_string(self.data_dir().join(SIGNED_IN_WITH))
                .is_ok_and(|method| method.trim() == self.access.id())
    }

    /// Notes that the profile's method signed in.
    pub(super) fn remember_sign_in(&self) {
        let _ = std::fs::write(self.data_dir().join(SIGNED_IN_WITH), self.access.id());
    }

    /// Forgets what [`Profile::remember_sign_in`] noted, as signing out does.
    pub(super) fn forget_sign_in(&self) {
        let _ = std::fs::remove_file(self.data_dir().join(SIGNED_IN_WITH));
    }

    /// Where the browser hoshi gives `agy` writes the sign-in page's address.
    pub(super) fn sign_in_link(&self) -> PathBuf {
        self.dir.join(SIGN_IN_LINK)
    }

    /// The database a conversation's steps are in; `None` for an id that names no file of
    /// its own.
    pub(super) fn conversation_database(&self, session_id: &str) -> Option<PathBuf> {
        let plain = !session_id.is_empty()
            && session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        plain.then(|| {
            self.data_dir()
                .join("conversations")
                .join(format!("{session_id}.db"))
        })
    }

    /// Where `agy` reads the profile's own configuration: hooks, MCP servers, skills.
    pub(super) fn config_dir(&self) -> PathBuf {
        self.dir.join("config")
    }

    /// Where each conversation keeps its transcript and the messages it receives.
    pub(super) fn brain_dir(&self) -> PathBuf {
        self.data_dir().join("brain")
    }

    /// The plan the session wrote in plan mode since `since`, as Markdown.
    pub(super) fn plan(&self, session_id: &str, since: std::time::SystemTime) -> Option<String> {
        self.conversation_database(session_id)?;
        let file = self
            .brain_dir()
            .join(session_id)
            .join("implementation_plan.md");
        let metadata = std::fs::symlink_metadata(&file).ok()?;
        if !metadata.is_file()
            || metadata.len() > MAX_PLAN_BYTES
            || metadata.modified().ok()? < since
        {
            return None;
        }
        std::fs::read_to_string(file)
            .ok()
            .filter(|plan| !plan.trim().is_empty())
    }

    /// Where a conversation's files are, for a session id `agy` gave.
    pub(super) fn conversation_files(&self, session_id: &str) -> Vec<PathBuf> {
        if self.conversation_database(session_id).is_none() {
            return Vec::new();
        }
        let conversations = self.data_dir().join("conversations");
        let mut files: Vec<PathBuf> = ["db", "db-wal", "db-shm", "db-journal", "meta"]
            .iter()
            .map(|extension| conversations.join(format!("{session_id}.{extension}")))
            .collect();
        files.push(self.data_dir().join("brain").join(session_id));
        files.push(
            self.data_dir()
                .join("annotations")
                .join(format!("{session_id}.pbtxt")),
        );
        files
    }

    /// Makes the profile's folders and the settings that pick the sign-in method, and brings
    /// in the user's own skills and rules.
    pub(super) fn prepare(&self) -> std::io::Result<()> {
        let _preparing = super::lock(&PREPARING);
        std::fs::create_dir_all(self.data_dir())?;
        keep_private(&self.dir)?;
        keep_private(&self.data_dir())?;
        let settings = self.data_dir().join("settings.json");
        let wanted = self.access.settings();
        if std::fs::read_to_string(&settings).ok().as_deref() != Some(wanted.as_str()) {
            std::fs::write(settings, wanted)?;
        }
        if let Some(home) = std::env::home_dir() {
            super::user_config::bring_in(&self.dir, &home.join(".gemini"));
        }
        Ok(())
    }

    /// `agy acp` on this profile, in its folder, with an environment of its own: `extra`
    /// added, nothing that signs it in otherwise than `api_key`, no update of itself, and a
    /// personal Google sign-in kept in the profile's files instead of the system keyring all
    /// profiles share, which `agy` skips over SSH only.
    pub(super) fn command(
        &self,
        binary: &Path,
        api_key: Option<&str>,
        extra: &[(String, String)],
    ) -> Command {
        let mut command = Command::new(binary);
        command
            .args(["acp", "--gemini-dir"])
            .arg(&self.dir)
            .args(["--app-data-dir", APP_DATA_DIR])
            .current_dir(&self.dir)
            .env_clear()
            .envs(environment(std::env::vars_os()));
        crate::updater::with_search_path(&mut command);
        with_ca_bundle(&mut command);
        command
            .envs(environment(extra.iter().cloned()))
            .env("GEMINI_HOME", &self.dir)
            .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("PYTHONUNBUFFERED", "1");
        if let Some((variable, key)) = self.access.key_variable().zip(api_key) {
            command.env(variable, key);
        }
        if self.access.method == AntigravitySignInMethod::GoogleAccount
            && std::env::var_os("SSH_CONNECTION").is_none()
        {
            command.env("SSH_CONNECTION", LOCAL_SSH_CONNECTION);
        }
        hide_console(&mut command);
        command
    }
}

/// `variables` without what [`REMOVED_ENVIRONMENT`] names.
fn environment<K: AsRef<OsStr>, V>(variables: impl IntoIterator<Item = (K, V)>) -> Vec<(K, V)> {
    variables
        .into_iter()
        .filter(|(key, _)| {
            let key = key.as_ref().to_string_lossy().to_ascii_uppercase();
            !REMOVED_ENVIRONMENT.contains(&key.as_str())
        })
        .collect()
}

fn with_ca_bundle(command: &mut Command) {
    if cfg!(target_os = "linux")
        && let Some(bundle) = ca_bundle(|name| std::env::var_os(name))
    {
        command.env("SSL_CERT_FILE", bundle);
    }
}

/// The CA bundle to point `SSL_CERT_FILE` at, unless the environment already names one.
fn ca_bundle(variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if variable("SSL_CERT_FILE").is_some() || variable("SSL_CERT_DIR").is_some() {
        return None;
    }
    variable("NIX_SSL_CERT_FILE")
        .map(PathBuf::from)
        .into_iter()
        .chain(CA_BUNDLES.iter().map(PathBuf::from))
        .find(|path| path.is_absolute() && path.is_file())
}

/// Leaves `path` to its owner alone, where the system has owners.
#[cfg(unix)]
fn keep_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if path.is_dir() { 0o700 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn keep_private(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_never_inherits_another_sign_in_or_profile() {
        let inherited = [
            ("PATH", "/usr/bin"),
            ("gemini_api_key", "secret"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/home/dev/adc.json"),
            ("GEMINI_HOME", "/home/dev/.gemini"),
            ("HOME", "/home/dev"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));
        let kept: Vec<String> = environment(inherited)
            .into_iter()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept, ["PATH", "HOME"]);
    }

    #[test]
    fn the_profile_names_the_method_and_its_project_but_no_key() {
        let access = |method, project: Option<&str>| Access {
            method,
            gcp_project: project.map(str::to_owned),
            gcp_location: Some(" us-central1 ".into()),
        };
        let settings = |access: &Access| {
            serde_json::from_str::<serde_json::Value>(&access.settings()).unwrap()
        };
        assert_eq!(
            settings(&access(AntigravitySignInMethod::GeminiApiKey, Some("acme"))),
            json!({ "auth": { "type": "gemini-api-key" } })
        );
        assert_eq!(
            settings(&access(
                AntigravitySignInMethod::GeminiEnterprise,
                Some("acme")
            )),
            json!({
                "auth": { "type": "oauth-business" },
                "gcp": { "project": "acme", "location": "us-central1" },
            })
        );
        let platform = access(AntigravitySignInMethod::AgentPlatform, None);
        assert_eq!(
            settings(&platform),
            json!({ "auth": { "type": "agent-platform" }, "gcp": { "location": "us-central1" } })
        );
        assert_eq!(platform.gcp(), None);
    }

    #[test]
    fn the_key_reaches_agy_only_for_a_method_that_reads_one() {
        let env = |method| {
            let profile = Profile::new("/home/dev/.hoshi/providers/antigravity".into())
                .with_access(Access {
                    method,
                    ..Access::default()
                });
            let command = profile.command(Path::new("agy"), Some("key-1"), &[]);
            command
                .get_envs()
                .filter_map(|(key, value)| Some((key.to_str()?.to_owned(), value?.to_owned())))
                .filter(|(key, _)| ["GEMINI_API_KEY", "GOOGLE_API_KEY"].contains(&key.as_str()))
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert!(env(AntigravitySignInMethod::GoogleAccount).is_empty());
        assert_eq!(
            env(AntigravitySignInMethod::GeminiApiKey),
            ["GEMINI_API_KEY"]
        );
        assert_eq!(
            env(AntigravitySignInMethod::AgentPlatform),
            ["GOOGLE_API_KEY"]
        );
    }

    #[test]
    fn only_the_personal_google_account_passes_for_ssh() {
        let ssh = |method| {
            let profile = Profile::new("/home/dev/.hoshi/providers/antigravity".into())
                .with_access(Access {
                    method,
                    ..Access::default()
                });
            profile
                .command(Path::new("agy"), None, &[])
                .get_envs()
                .any(|(key, value)| {
                    key == "SSH_CONNECTION" && value == Some(OsStr::new(LOCAL_SSH_CONNECTION))
                })
        };
        if std::env::var_os("SSH_CONNECTION").is_none() {
            assert!(ssh(AntigravitySignInMethod::GoogleAccount));
        }
        assert!(!ssh(AntigravitySignInMethod::GeminiEnterprise));
        assert!(!ssh(AntigravitySignInMethod::GeminiApiKey));
        assert!(!ssh(AntigravitySignInMethod::AgentPlatform));
    }

    #[test]
    fn a_sign_in_hoshi_ran_counts_only_for_its_method() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-signed-in-{}", std::process::id()));
        let enterprise = Profile::new(dir.clone()).with_access(Access {
            method: AntigravitySignInMethod::GeminiEnterprise,
            ..Access::default()
        });
        let personal = Profile::new(dir.clone());
        enterprise.prepare().unwrap();
        assert!(!enterprise.signed_in());

        enterprise.remember_sign_in();
        assert!(enterprise.signed_in());
        assert!(!personal.signed_in());

        enterprise.forget_sign_in();
        assert!(!enterprise.signed_in());
        std::fs::write(dir.join(APP_DATA_DIR).join(SIGN_IN_FILES[0]), "token").unwrap();
        assert!(personal.signed_in());
        assert!(!enterprise.signed_in());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_threads_environment_reaches_agy_but_never_another_sign_in() {
        let dir = PathBuf::from("/home/dev/.hoshi/providers/antigravity");
        let profile = Profile::new(dir.clone());
        let extra = [
            ("GEMINI_API_KEY", "other-key"),
            ("gemini_home", "/home/dev/.gemini"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/home/dev/adc.json"),
            ("PROJECT_FLAG", "1"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        let command = profile.command(Path::new("agy"), None, &extra);
        let env = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .and_then(|(_, value)| value)
                .map(|value| value.to_owned())
        };
        assert_eq!(env("PROJECT_FLAG"), Some("1".into()));
        assert_eq!(env("GEMINI_HOME"), Some(dir.clone().into_os_string()));
        assert_eq!(env("GEMINI_API_KEY"), None);
        assert_eq!(env("GOOGLE_APPLICATION_CREDENTIALS"), None);
        assert_eq!(command.get_current_dir(), Some(dir.as_path()));
    }

    #[test]
    fn the_ca_bundle_is_one_that_exists_unless_one_is_named() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = dir.join("ca.pem");
        std::fs::write(&bundle, "certificates").unwrap();
        let nix = |named: Option<&'static str>| {
            let bundle = bundle.clone();
            move |name: &str| match name {
                "NIX_SSL_CERT_FILE" => Some(bundle.clone().into_os_string()),
                _ if Some(name) == named => Some(OsString::from("/etc/certs")),
                _ => None,
            }
        };
        assert_eq!(ca_bundle(nix(None)), Some(bundle.clone()));
        assert_eq!(ca_bundle(nix(Some("SSL_CERT_FILE"))), None);
        assert_eq!(ca_bundle(nix(Some("SSL_CERT_DIR"))), None);
        assert_ne!(
            ca_bundle(|name| (name == "NIX_SSL_CERT_FILE").then(|| "ca.pem".into())),
            Some(PathBuf::from("ca.pem"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usage_reads_a_copy_of_the_sign_in_in_a_home_of_its_own() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-usage-{}", std::process::id()));
        let profile = Profile::new(dir.clone());
        assert!(profile.usage_command(Path::new("agy")).is_none());
        std::fs::create_dir_all(dir.join(APP_DATA_DIR)).unwrap();
        std::fs::write(dir.join(APP_DATA_DIR).join(SIGN_IN_FILES[0]), "token").unwrap();
        let command = profile.usage_command(Path::new("agy")).unwrap();
        let home = dir.join(USAGE_HOME);
        assert_eq!(command.get_current_dir(), Some(home.as_path()));
        let env = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(|value| value.to_owned())
        };
        assert_eq!(env("HOME"), Some(home.clone().into_os_string()));
        assert_eq!(
            std::fs::read_to_string(profile.usage_sign_in()).unwrap(),
            "token"
        );
        std::fs::remove_file(dir.join(APP_DATA_DIR).join(SIGN_IN_FILES[0])).unwrap();
        assert!(profile.usage_command(Path::new("agy")).is_none());
        assert!(!profile.usage_sign_in().exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_profile_picks_the_google_sign_in() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-profile-{}", std::process::id()));
        let profile = Profile::new(dir.clone());
        profile.prepare().unwrap();
        let settings = std::fs::read_to_string(dir.join(APP_DATA_DIR).join("settings.json"));
        assert_eq!(
            settings.unwrap(),
            "{\"auth\":{\"type\":\"oauth-personal\"}}\n"
        );
        assert!(!profile.signed_in());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(APP_DATA_DIR))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plan_counts_only_when_written_since_its_prompt() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-plan-{}", std::process::id()));
        let profile = Profile::new(dir.clone());
        let session = profile.brain_dir().join("session-1");
        std::fs::create_dir_all(&session).unwrap();
        let before = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        assert_eq!(profile.plan("session-1", before), None);
        std::fs::write(
            session.join("implementation_plan.md"),
            "# Plan

1. Edit",
        )
        .unwrap();
        assert_eq!(
            profile.plan("session-1", before).as_deref(),
            Some(
                "# Plan

1. Edit"
            )
        );
        let after = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        assert_eq!(profile.plan("session-1", after), None);
        assert_eq!(profile.plan("../session-1", before), None);
        let long = "x".repeat(MAX_PLAN_BYTES as usize + 1);
        std::fs::write(session.join("implementation_plan.md"), long).unwrap();
        assert_eq!(profile.plan("session-1", before), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
