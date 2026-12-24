//! Markdown files read for the panel to show as documents.

use crate::table::{TableFailure, read_text};
use std::path::Path;

/// Most of a file read; the rest is left out.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;

const EXTENSIONS: &[&str] = &["md", "markdown"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownFile {
    pub text: String,
    /// The file was larger than [`MAX_BYTES`] and only its start was read.
    pub truncated: bool,
}

pub fn is_markdown(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && !stem.ends_with(['/', '\\'])
            && EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// Reads the file at `path`; the error is the reason it couldn't.
pub fn read(path: &Path) -> Result<MarkdownFile, String> {
    read_up_to(path, MAX_BYTES)
}

fn read_up_to(path: &Path, max: u64) -> Result<MarkdownFile, String> {
    match read_text(path, max) {
        Ok((text, truncated)) => Ok(MarkdownFile { text, truncated }),
        Err(TableFailure::Read(reason)) => Err(reason),
        Err(TableFailure::TooLarge) => Err("too large".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_files_are_told_by_their_extension() {
        assert!(is_markdown("C:\\dev\\shop\\README.MD"));
        assert!(is_markdown("/home/dev/shop/plan.markdown"));
        assert!(!is_markdown("/home/dev/shop/.md"));
        assert!(!is_markdown("/home/dev/shop.md/main.rs"));
        assert!(!is_markdown("/home/dev/shop/md"));
    }

    #[test]
    fn a_file_past_the_limit_is_cut_at_its_last_whole_line() {
        let path = std::env::temp_dir().join(format!("hoshi-markdown-{}.md", std::process::id()));
        std::fs::write(&path, "# Plan\n\nFirst step\n").unwrap();
        let cut = read_up_to(&path, 12);
        let whole = read(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            cut,
            Ok(MarkdownFile {
                text: "# Plan\n\n".into(),
                truncated: true
            })
        );
        assert!(whole.is_ok_and(|file| !file.truncated && file.text.ends_with("step\n")));
        assert!(read(&path).is_err());
    }
}
