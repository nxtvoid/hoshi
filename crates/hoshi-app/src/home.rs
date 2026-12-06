//! hoshi keeps everything in one folder: `~/.hoshi`, or `~/.hoshi-dev` for development builds
//! so they never touch the installed app's data. `HOSHI_HOME` points it elsewhere.

use std::io;
use std::path::{Path, PathBuf};

const SETTINGS_FILE: &str = "settings.json";

pub fn settings_path(home: &Path) -> PathBuf {
    home.join(SETTINGS_FILE)
}

/// Where Antigravity keeps hoshi's Google sign-in and its conversations, apart from the
/// user's own `~/.gemini`.
pub fn antigravity_profile(home: &Path) -> PathBuf {
    home.join("providers").join("antigravity")
}

pub fn resolve() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("HOSHI_HOME").filter(|dir| !dir.is_empty()) {
        let dir = PathBuf::from(dir);
        return if dir.is_absolute() {
            Ok(dir)
        } else {
            Ok(std::env::current_dir()?.join(dir))
        };
    }
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("no home folder"))?;
    let name = if cfg!(debug_assertions) {
        ".hoshi-dev"
    } else {
        ".hoshi"
    };
    Ok(home.join(name))
}

/// Removes the file older versions kept every prompt in, across threads, which outlived the
/// threads they were sent in.
pub fn forget_prompt_history(home: &Path) {
    let _ = std::fs::remove_file(home.join("prompt-history.json"));
}

#[cfg(test)]
mod tests {
    use super::forget_prompt_history;

    #[test]
    fn the_prompt_history_of_older_versions_goes() {
        let home = std::env::temp_dir().join(format!("hoshi-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let file = home.join("prompt-history.json");
        std::fs::write(&file, r#"["a token"]"#).unwrap();

        forget_prompt_history(&home);
        forget_prompt_history(&home);

        assert!(!file.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
