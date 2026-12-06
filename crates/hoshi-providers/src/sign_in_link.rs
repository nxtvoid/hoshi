//! What an agent CLI runs as its browser while hoshi signs it in: the hoshi program, started
//! with [`FLAG`] and the sign-in page's address, writes the address down for hoshi, which
//! opens it itself, instead of a page opening on its own.

use serde_json::Value;
use std::io::Write;
use std::path::Path;

const FLAG: &str = "--sign-in-link";
/// Names the file the program writes the address to.
pub(crate) const FILE_VARIABLE: &str = "HOSHI_SIGN_IN_LINK";
const MARKER: &str = "__HOSHI_SIGN_IN_LINK__";
const MAX_LINE_LEN: usize = 32 * 1024;

/// Writes the address down when the program was started for it, and gives the code to exit
/// with. Exits 0 even when nobody reads it, so the CLI never falls back to a browser.
pub fn serve() -> Option<i32> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()? != FLAG {
        return None;
    }
    let url = arguments
        .next()
        .and_then(|url| url.into_string().ok())
        .unwrap_or_default();
    let line = line_for(&url);
    if let Some(file) = std::env::var_os(FILE_VARIABLE) {
        let _ = std::fs::write(file, &line);
    }
    let _ = std::io::stderr().write_all(line.as_bytes());
    Some(0)
}

fn line_for(url: &str) -> String {
    format!("{MARKER}{}\n", Value::String(url.to_owned()))
}

/// The address a line [`serve`] wrote holds.
pub(crate) fn link_in(line: &str) -> Option<String> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.len() > MAX_LINE_LEN {
        return None;
    }
    serde_json::from_str(line.strip_prefix(MARKER)?).ok()
}

/// What `BROWSER` holds to run `program` as [`serve`] does. Python's `webbrowser` splits it
/// on the path separator, then each part as a POSIX shell would; `None` for a path that can't
/// survive that.
pub(crate) fn browser_command(program: &Path) -> Option<String> {
    let program = program.to_str()?;
    let program = if cfg!(windows) {
        program.replace('\\', "/")
    } else {
        program.to_owned()
    };
    let separator = if cfg!(windows) { ';' } else { ':' };
    let unsafe_path = program.is_empty()
        || program.contains(separator)
        || program.contains(['\r', '\n', '\0'])
        || program.contains("%s");
    if unsafe_path {
        return None;
    }
    Some([program.as_str(), FLAG, "%s"].map(quoted).join(" "))
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_written_link_reads_back_whatever_it_holds() {
        let url = "https://accounts.google.com/o/oauth2/v2/auth?state=a\nb&x='y'";
        assert_eq!(link_in(&line_for(url)).as_deref(), Some(url));
        assert_eq!(link_in("https://accounts.google.com/"), None);
        assert_eq!(link_in(&format!("{MARKER}not json")), None);
    }

    #[test]
    fn the_browser_runs_the_program_with_the_link_alone() {
        let program = if cfg!(windows) {
            PathBuf::from(r"C:\Program Files\hoshi's\hoshi.exe")
        } else {
            PathBuf::from("/opt/hoshi's/hoshi")
        };
        let expected = if cfg!(windows) {
            r#"'C:/Program Files/hoshi'"'"'s/hoshi.exe' '--sign-in-link' '%s'"#
        } else {
            r#"'/opt/hoshi'"'"'s/hoshi' '--sign-in-link' '%s'"#
        };
        assert_eq!(browser_command(&program).as_deref(), Some(expected));
    }

    #[test]
    fn a_path_the_browser_variable_would_split_or_fill_is_refused() {
        let separator = if cfg!(windows) { ';' } else { ':' };
        for path in [
            format!("/opt/a{separator}b/hoshi"),
            "/opt/%s/hoshi".to_owned(),
            "/opt/a\nb/hoshi".to_owned(),
            String::new(),
        ] {
            assert_eq!(browser_command(Path::new(&path)), None, "{path:?}");
        }
    }
}
