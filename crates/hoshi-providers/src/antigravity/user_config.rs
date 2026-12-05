//! The user's own skills, rules and MCP servers, from `~/.gemini`, brought into hoshi's private
//! profile: the skill folders linked, the files linked or, on Windows, copied.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const SKILL_FOLDERS: [&[&str]; 2] = [&["config", "skills"], &["antigravity-cli", "skills"]];
const USER_FILES: [&[&str]; 4] = [
    &["AGENTS.md"],
    &["GEMINI.md"],
    &["config", "skills.json"],
    &["config", "mcp_config.json"],
];
/// The digest of each file last copied into the profile, so a copy the profile changed stays
/// its own.
const COPIES_FILE: &str = ".hoshi-rule-copies.json";

/// Brings `user`'s skills, rules and MCP servers, a `~/.gemini`, into `profile`. Best effort:
/// what can't be linked or copied is left as it is.
pub(super) fn bring_in(profile: &Path, user: &Path) {
    if points_to(profile, user) {
        return;
    }
    for segments in SKILL_FOLDERS {
        let _ = link_folder(&joined(profile, segments), &joined(user, segments));
    }
    if cfg!(windows) {
        copy_rules(profile, user);
    } else {
        for segments in USER_FILES {
            let _ = link_file(&joined(profile, segments), &joined(user, segments));
        }
    }
}

fn joined(base: &Path, segments: &[&str]) -> PathBuf {
    segments
        .iter()
        .fold(base.to_path_buf(), |path, segment| path.join(segment))
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

fn points_to(link: &Path, target: &Path) -> bool {
    match (dunce::canonicalize(link), dunce::canonicalize(target)) {
        (Ok(link), Ok(target)) => link == target,
        _ => false,
    }
}

fn link_folder(link: &Path, target: &Path) -> std::io::Result<()> {
    if !target.is_dir() {
        if is_link(link) {
            remove_link(link)?;
        }
        return Ok(());
    }
    if is_link(link) {
        if points_to(link, target) {
            return Ok(());
        }
        remove_link(link)?;
    } else if link.exists() {
        fs::remove_dir(link)?;
    }
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    folder_link(target, link)
}

fn link_file(link: &Path, target: &Path) -> std::io::Result<()> {
    if !target.is_file() {
        if is_link(link) {
            remove_link(link)?;
        }
        return Ok(());
    }
    if is_link(link) {
        if points_to(link, target) {
            return Ok(());
        }
        remove_link(link)?;
    } else if is_placeholder(link) {
        fs::remove_file(link)?;
    } else if link.exists() {
        return Ok(());
    }
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    file_link(target, link)
}

/// An empty file `agy` leaves where it found none of the user's.
fn is_placeholder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0)
}

fn remove_link(link: &Path) -> std::io::Result<()> {
    fs::remove_file(link).or_else(|_| fs::remove_dir(link))
}

#[cfg(unix)]
fn folder_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(unix)]
fn file_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// A junction, which Windows makes without the rights a symbolic link needs.
#[cfg(windows)]
fn folder_link(target: &Path, link: &Path) -> std::io::Result<()> {
    junction::create(target, link)
}

#[cfg(windows)]
fn file_link(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Copies the user's files, each refreshed while the profile's copy is the one hoshi wrote.
fn copy_rules(profile: &Path, user: &Path) {
    let record = profile.join(COPIES_FILE);
    let mut copies: BTreeMap<String, String> = fs::read_to_string(&record)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for segments in USER_FILES {
        let key = segments.join("/");
        let copy = joined(profile, segments);
        if is_link(&copy) {
            copies.remove(&key);
            continue;
        }
        let current = fs::read(&copy).ok().filter(|bytes| !bytes.is_empty());
        if let Some(current) = &current
            && copies.get(&key) != Some(&digest(current))
        {
            copies.remove(&key);
            continue;
        }
        match fs::read(joined(user, segments)) {
            Ok(source) => {
                let written = copy
                    .parent()
                    .map_or(Ok(()), fs::create_dir_all)
                    .and_then(|()| fs::write(&copy, &source));
                if written.is_ok() {
                    copies.insert(key, digest(&source));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if current.is_some() {
                    let _ = fs::remove_file(&copy);
                }
                copies.remove(&key);
            }
            Err(_) => {}
        }
    }
    if let Ok(text) = serde_json::to_string(&copies) {
        let _ = fs::write(record, text);
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Homes {
        root: PathBuf,
    }

    impl Homes {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("hoshi-agy-user-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("profile")).unwrap();
            fs::create_dir_all(root.join("user")).unwrap();
            Self { root }
        }

        fn profile(&self) -> PathBuf {
            self.root.join("profile")
        }

        fn user(&self) -> PathBuf {
            self.root.join("user")
        }
    }

    impl Drop for Homes {
        fn drop(&mut self) {
            for segments in SKILL_FOLDERS {
                let _ = remove_link(&joined(&self.profile(), segments));
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn the_users_skills_and_rules_reach_the_profile() {
        let homes = Homes::new("bring");
        let skill = homes.user().join("config").join("skills").join("review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "---\nname: review\n---\n").unwrap();
        fs::write(homes.user().join("AGENTS.md"), "Be terse.").unwrap();
        fs::create_dir_all(homes.profile().join("config").join("skills")).unwrap();

        bring_in(&homes.profile(), &homes.user());
        bring_in(&homes.profile(), &homes.user());

        let linked = homes
            .profile()
            .join("config")
            .join("skills")
            .join("review")
            .join("SKILL.md");
        assert!(linked.is_file());
        assert!(
            !homes
                .profile()
                .join("antigravity-cli")
                .join("skills")
                .exists()
        );
        assert_eq!(
            fs::read_to_string(homes.profile().join("AGENTS.md")).unwrap(),
            "Be terse."
        );
        assert!(!homes.profile().join("GEMINI.md").exists());
    }

    #[test]
    fn a_skill_folder_the_profile_filled_itself_stays() {
        let homes = Homes::new("own");
        fs::create_dir_all(homes.user().join("config").join("skills")).unwrap();
        let own = homes.profile().join("config").join("skills").join("mine");
        fs::create_dir_all(&own).unwrap();

        bring_in(&homes.profile(), &homes.user());

        assert!(own.is_dir());
        assert!(!is_link(&homes.profile().join("config").join("skills")));
    }

    #[test]
    fn an_empty_placeholder_gives_way_to_the_users_mcp_servers() {
        let homes = Homes::new("placeholder");
        let config = ["config", "mcp_config.json"];
        fs::create_dir_all(homes.user().join("config")).unwrap();
        fs::write(joined(&homes.user(), &config), "{\"mcpServers\":{}}").unwrap();
        fs::create_dir_all(homes.profile().join("config")).unwrap();
        fs::write(joined(&homes.profile(), &config), "").unwrap();

        bring_in(&homes.profile(), &homes.user());

        assert_eq!(
            fs::read_to_string(joined(&homes.profile(), &config)).unwrap(),
            "{\"mcpServers\":{}}"
        );
    }

    #[test]
    fn a_profile_that_is_the_users_own_folder_is_left_alone() {
        let homes = Homes::new("same");
        let skills = homes.user().join("config").join("skills");
        fs::create_dir_all(&skills).unwrap();

        bring_in(&homes.user(), &homes.user());

        assert!(skills.is_dir());
        assert!(!is_link(&skills));
    }

    #[cfg(windows)]
    #[test]
    fn a_skill_folder_links_under_a_path_a_shell_would_split() {
        let homes = Homes::new("r&d%PATH%");
        let skill = homes.user().join("config").join("skills").join("review");
        fs::create_dir_all(&skill).unwrap();

        bring_in(&homes.profile(), &homes.user());

        assert!(
            homes
                .profile()
                .join("config")
                .join("skills")
                .join("review")
                .is_dir()
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_rule_that_is_not_utf8_is_copied_and_kept() {
        let homes = Homes::new("utf16");
        let utf16 = [0xFF, 0xFE, b'H', 0, b'i', 0];
        fs::write(homes.user().join("AGENTS.md"), "Be terse.").unwrap();
        bring_in(&homes.profile(), &homes.user());
        fs::write(homes.user().join("AGENTS.md"), utf16).unwrap();

        bring_in(&homes.profile(), &homes.user());

        assert_eq!(fs::read(homes.profile().join("AGENTS.md")).unwrap(), utf16);
    }

    #[cfg(windows)]
    #[test]
    fn a_rule_the_profile_changed_is_not_copied_over() {
        let homes = Homes::new("rules");
        fs::write(homes.user().join("GEMINI.md"), "First.").unwrap();
        bring_in(&homes.profile(), &homes.user());
        fs::write(homes.user().join("GEMINI.md"), "Second.").unwrap();
        bring_in(&homes.profile(), &homes.user());
        assert_eq!(
            fs::read_to_string(homes.profile().join("GEMINI.md")).unwrap(),
            "Second."
        );
        fs::write(homes.profile().join("GEMINI.md"), "Edited here.").unwrap();
        fs::write(homes.user().join("GEMINI.md"), "Third.").unwrap();
        bring_in(&homes.profile(), &homes.user());
        assert_eq!(
            fs::read_to_string(homes.profile().join("GEMINI.md")).unwrap(),
            "Edited here."
        );
    }
}
