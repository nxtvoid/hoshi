//! The user's own skills and rules, from `~/.gemini`, brought into hoshi's private profile:
//! the skill folders linked, the rule files linked or, on Windows, copied.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const SKILL_FOLDERS: [&[&str]; 2] = [&["config", "skills"], &["antigravity-cli", "skills"]];
const RULE_FILES: [&[&str]; 3] = [&["AGENTS.md"], &["GEMINI.md"], &["config", "skills.json"]];
/// The rule files last copied into the profile, so a copy the profile changed stays its own.
const COPIES_FILE: &str = ".hoshi-rule-copies.json";

/// Brings `user`'s skills and rules, a `~/.gemini`, into `profile`. Best effort: what can't be
/// linked or copied is left as it is.
pub(super) fn bring_in(profile: &Path, user: &Path) {
    for segments in SKILL_FOLDERS {
        let _ = link_folder(&joined(profile, segments), &joined(user, segments));
    }
    if cfg!(windows) {
        copy_rules(profile, user);
    } else {
        for segments in RULE_FILES {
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
    } else if link.exists() {
        return Ok(());
    }
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    file_link(target, link)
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
    let mut command = std::process::Command::new("cmd");
    command
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::process::hide_console(&mut command);
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("mklink failed"))
    }
}

#[cfg(windows)]
fn file_link(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Copies the rule files, each refreshed while the profile's copy is the one hoshi wrote.
fn copy_rules(profile: &Path, user: &Path) {
    let record = profile.join(COPIES_FILE);
    let mut copies: BTreeMap<String, String> = fs::read_to_string(&record)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for segments in RULE_FILES {
        let key = segments.join("/");
        let copy = joined(profile, segments);
        let current = fs::read_to_string(&copy).ok();
        if current.is_some() && current.as_ref() != copies.get(&key) {
            copies.remove(&key);
            continue;
        }
        match fs::read_to_string(joined(user, segments)) {
            Ok(source) => {
                let written = copy
                    .parent()
                    .map_or(Ok(()), fs::create_dir_all)
                    .and_then(|()| fs::write(&copy, &source));
                if written.is_ok() {
                    copies.insert(key, source);
                }
            }
            Err(_) => {
                if current.is_some() {
                    let _ = fs::remove_file(&copy);
                }
                copies.remove(&key);
            }
        }
    }
    if let Ok(text) = serde_json::to_string(&copies) {
        let _ = fs::write(record, text);
    }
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
