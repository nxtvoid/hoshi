//! What a markdown file needs that a message doesn't: links that start from its folder, and
//! the YAML some open with.

use super::{is_windows_path, percent_decoded, without_line};
use std::borrow::Cow;

/// Whether `url` starts with a scheme, as `mailto:` or `C:` do and `main.rs:12` doesn't.
fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let line = scheme.contains('.') && rest.starts_with(|char: char| char.is_ascii_digit());
    !line
        && scheme.starts_with(|char: char| char.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || matches!(char, '+' | '-' | '.'))
}

/// The file a relative link names from `folder`, without the `:line`, `?query` or `#section`
/// after it. `None` for any other link.
pub fn relative_path(url: &str, folder: &str) -> Option<String> {
    let path = url.split(['#', '?']).next()?;
    if path.is_empty() || path.starts_with(['/', '\\']) || has_scheme(path) {
        return None;
    }
    let path = percent_decoded(path);
    if path.contains(['\n', '\r']) {
        return None;
    }
    let windows = is_windows_path(folder);
    let separators: &[char] = if windows { &['/', '\\'] } else { &['/'] };
    let mut parts: Vec<&str> = folder
        .split(separators)
        .filter(|part| !part.is_empty())
        .collect();
    let root = usize::from(windows);
    for part in without_line(&path).split(separators) {
        match part {
            "" | "." => {}
            ".." if parts.len() > root => {
                parts.pop();
            }
            ".." => {}
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    Some(match (windows, parts.len()) {
        (true, 1) => format!("{joined}/"),
        (true, _) => joined,
        (false, _) => format!("/{joined}"),
    })
}

/// Whether a link in a file anyone may have written can go to the system: a page or an email,
/// not a share or an address another app acts on.
pub fn opens_on_the_web(url: &str) -> bool {
    ["https://", "http://", "mailto:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

/// A fence that holds `code`, longer than any it has inside.
pub fn fence(code: &str) -> String {
    let longest = code
        .split(|char| char != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

/// Whether `text` starts as a YAML mapping does, comments aside.
fn is_mapping(text: &str) -> bool {
    let Some(line) = text.lines().find(|line| !line.starts_with('#')) else {
        return false;
    };
    line.split_once(':').is_some_and(|(key, value)| {
        !key.is_empty()
            && !key.starts_with([' ', '\t', '-', '`', '*', '['])
            && (value.is_empty() || value.starts_with([' ', '\t']))
    })
}

/// `text` with the YAML between `---` lines it opens with, if any, as a fenced block, so it
/// reads as data instead of as a rule and a heading.
pub fn fenced_front_matter(text: &str) -> Cow<'_, str> {
    let Some((first, rest)) = text.split_once('\n') else {
        return Cow::Borrowed(text);
    };
    if first.trim_end() != "---" {
        return Cow::Borrowed(text);
    }
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            let (yaml, after) = (&rest[..end], &rest[end + line.len()..]);
            if !is_mapping(yaml) {
                return Cow::Borrowed(text);
            }
            let fence = fence(yaml);
            return Cow::Owned(format!("{fence}yaml\n{yaml}{fence}\n\n{after}"));
        }
        end += line.len();
    }
    Cow::Borrowed(text)
}

#[cfg(test)]
mod tests {
    use super::{fenced_front_matter, opens_on_the_web, relative_path};

    #[test]
    fn relative_links_start_from_the_folder() {
        let from = |url: &str| relative_path(url, "/home/dev/shop/docs/");
        assert_eq!(
            from("schema.sql").as_deref(),
            Some("/home/dev/shop/docs/schema.sql")
        );
        assert_eq!(
            from("./img/a%20b.png?raw=true").as_deref(),
            Some("/home/dev/shop/docs/img/a b.png")
        );
        assert_eq!(
            from("../src/main.rs:12").as_deref(),
            Some("/home/dev/shop/src/main.rs")
        );
        assert_eq!(
            from("notes.md#steps").as_deref(),
            Some("/home/dev/shop/docs/notes.md")
        );
        assert_eq!(from("../../../../../a.md").as_deref(), Some("/a.md"));
        assert_eq!(
            relative_path("..\\a.md", "C:\\dev\\shop\\").as_deref(),
            Some("C:/dev/a.md")
        );
        assert_eq!(
            relative_path("../../../a.md", "C:/dev/").as_deref(),
            Some("C:/a.md")
        );
        assert_eq!(relative_path("..", "C:/dev/").as_deref(), Some("C:/"));
    }

    #[test]
    fn other_links_are_not_relative() {
        for url in [
            "",
            "#steps",
            "/etc/hosts",
            "//cdn.example.com/a.png",
            "https://example.com",
            "mailto:test@example.com",
            "tel:123",
            "C:/dev/a.md",
            "a%0Ab.md",
        ] {
            assert_eq!(relative_path(url, "/home/dev"), None, "{url}");
        }
    }

    #[test]
    fn a_document_sends_only_pages_and_emails_to_the_system() {
        assert!(opens_on_the_web("HTTPS://example.com"));
        assert!(opens_on_the_web("mailto:test@example.com"));
        for url in [
            "//share.example.com/docs/a.exe",
            "file://share.example.com/docs/a.bat",
            "search-ms:query=a",
            "http",
            "…",
        ] {
            assert!(!opens_on_the_web(url), "{url}");
        }
    }

    #[test]
    fn opening_yaml_becomes_a_fenced_block() {
        assert_eq!(
            fenced_front_matter("---\r\ntitle: Plan\r\n---\r\n# Plan\r\n"),
            "```yaml\ntitle: Plan\r\n```\n\n# Plan\r\n"
        );
        assert_eq!(
            fenced_front_matter("---\nnote: a ``` b\n---\n"),
            "````yaml\nnote: a ``` b\n````\n\n"
        );
        for text in [
            "# Plan\n\n---\n",
            "---\n\nafter a rule\n",
            "---\n---\n",
            "---\n\n# Plan\n\nNote: read it\n\n---\n",
            "---\nA first paragraph\n\n---\n",
            "---",
        ] {
            assert_eq!(fenced_front_matter(text), text);
        }
    }
}
