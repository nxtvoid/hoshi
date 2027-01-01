//! The images in a Bitbucket pull request's comments. Bitbucket gives them only to a
//! signed-in browser, never to a token, so agents ask the user to paste the ones they need.

use hoshi_core::CommentImage;
use sha2::{Digest, Sha256};

/// How far the text and the address of an image are looked for.
const MAX_ALT_BYTES: usize = 500;
const MAX_URL_BYTES: usize = 2_000;
const ID_CHARS: usize = 6;

/// The owner of the images in a pull request's description.
pub(crate) const DESCRIPTION: &str = "description";

/// `body` with each image only a browser can load replaced by its id, and those images, each
/// once. An id is `owner`, the comment it is in, and part of its address's hash, so it stays
/// the same when the comment is edited.
pub(crate) fn mark(owner: &str, body: &str) -> (String, Vec<CommentImage>) {
    let mut marked = String::with_capacity(body.len());
    let mut images: Vec<CommentImage> = Vec::new();
    let mut rest = body;
    let mut fences_close = true;
    while let Some(at) = rest.find(['!', '`', '~']) {
        let (before, found) = rest.split_at(at);
        marked.push_str(before);
        if found.starts_with('~') {
            let mut code = run_length(found, b'~');
            if code >= 3 && fences_close && starts_line(&marked) {
                match tilde_block_length(found, code) {
                    Some(block) => code = block,
                    None => fences_close = false,
                }
            }
            marked.push_str(&found[..code]);
            rest = &found[code..];
            continue;
        }
        if found.starts_with('`') {
            let code = code_length(found);
            marked.push_str(&found[..code]);
            rest = &found[code..];
            continue;
        }
        let Some((url, after)) = image_at(found).filter(|(url, _)| needs_browser(url)) else {
            marked.push('!');
            rest = &found[1..];
            continue;
        };
        let id = format!("{owner}-{}", &address_hash(url)[..ID_CHARS]);
        marked.push_str(&format!("[image {id}]"));
        if !images.iter().any(|image| image.id == id) {
            images.push(CommentImage {
                id,
                url: url.to_owned(),
            });
        }
        rest = without_attributes(after);
    }
    marked.push_str(rest);
    (marked, images)
}

/// `body` marked and cut after `chars` characters, or after the id those end in the middle of.
pub(crate) fn mark_and_cut(owner: &str, body: &str, chars: usize) -> String {
    let (marked, images) = mark(owner, body);
    let Some((limit, _)) = marked.char_indices().nth(chars) else {
        return marked;
    };
    let end = images
        .iter()
        .flat_map(|image| {
            let id = format!("[image {}]", image.id);
            marked
                .match_indices(&id)
                .map(|(at, id)| at..at + id.len())
                .collect::<Vec<_>>()
        })
        .find(|id| id.start < limit && limit < id.end)
        .map_or(limit, |id| id.end);
    format!("{}… [cut]", &marked[..end])
}

pub(crate) fn address_hash(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn run_length(text: &str, of: u8) -> usize {
    text.bytes().take_while(|byte| *byte == of).count()
}

/// Whether what follows `before` starts a line, besides an indent too short to be code.
fn starts_line(before: &str) -> bool {
    let line = before.trim_end_matches(' ');
    before.len() - line.len() <= 3 && (line.is_empty() || line.ends_with('\n'))
}

/// The length of the block of code `text` opens with `open` tildes, up to the line that
/// closes it.
fn tilde_block_length(text: &str, open: usize) -> Option<usize> {
    let mut end = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        end += line.len();
        let fence = line.trim();
        if index > 0 && fence.len() >= open && fence.bytes().all(|byte| byte == b'~') {
            return Some(end);
        }
    }
    None
}

/// The length of the code `text` starts with, up to its closing backticks; only the
/// backticks when nothing closes them.
fn code_length(text: &str) -> usize {
    let ticks = |text: &str| run_length(text, b'`');
    let open = ticks(text);
    let fenced = open >= 3;
    let mut at = open;
    while let Some(next) = text[at..].find('`') {
        if !fenced && text[at..at + next].contains("\n\n") {
            break;
        }
        at += next;
        let close = ticks(&text[at..]);
        at += close;
        if close == open || (fenced && close > open) {
            return at;
        }
    }
    open
}

/// The address of the markdown image `text` starts with, and what follows it, all on one
/// line.
fn image_at(text: &str) -> Option<(&str, &str)> {
    let (_, after) = closed(text.strip_prefix("![")?, b'[', b']', MAX_ALT_BYTES)?;
    let (target, after) = closed(after.strip_prefix('(')?, b'(', b')', MAX_URL_BYTES)?;
    let url = match target.trim_start().strip_prefix('<') {
        Some(quoted) => quoted.split_once('>')?.0,
        None => target.split_whitespace().next()?,
    };
    Some((url, after))
}

/// `text` split at the `close` that matches an `open` before it, on its first line and within
/// `limit` bytes. One after a backslash is text.
fn closed(text: &str, open: u8, close: u8, limit: usize) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate().take(limit) {
        if byte == b'\n' {
            return None;
        }
        if escaped || byte == b'\\' {
            escaped = !escaped;
        } else if byte == open {
            depth += 1;
        } else if byte == close {
            if depth == 0 {
                return Some((&text[..at], &text[at + 1..]));
            }
            depth -= 1;
        }
    }
    None
}

/// Skips the `{: data-layout='center' }` Bitbucket writes after an image.
fn without_attributes(text: &str) -> &str {
    text.strip_prefix("{:")
        .and_then(|attributes| closed(attributes, b'{', b'}', MAX_ALT_BYTES))
        .map_or(text, |(_, after)| after)
}

fn needs_browser(url: &str) -> bool {
    url.strip_prefix("https://bitbucket.org/")
        .and_then(|path| path.split(['?', '#']).next())
        .is_some_and(|path| path.contains("/images/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOT: &str = "https://bitbucket.org/%7B%7D/%7Bshop%7D/images/1-shot.png";
    const NEW: &str = "https://bitbucket.org/%7B%7D/%7Bshop%7D/images/2-new(1).png";

    fn id(url: &str) -> String {
        format!("41-{}", &address_hash(url)[..ID_CHARS])
    }

    fn marked(body: &str) -> (String, Vec<String>) {
        let (text, images) = mark("41", body);
        (text, images.into_iter().map(|image| image.url).collect())
    }

    #[test]
    fn each_image_only_a_browser_loads_gets_an_id() {
        let body = format!(
            "Before:\n\n![]({SHOT}){{: data-layout='center' }}\n\nAfter ![new [look]]({NEW} \"title\"), ![](<{SHOT}>) again"
        );

        let (text, urls) = marked(&body);

        let (shot, new) = (id(SHOT), id(NEW));
        assert_eq!(
            text,
            format!("Before:\n\n[image {shot}]\n\nAfter [image {new}], [image {shot}] again")
        );
        assert_eq!(urls, [SHOT, NEW]);
    }

    #[test]
    fn an_id_survives_an_edit_that_moves_its_image() {
        let before = mark("41", &format!("![]({SHOT})")).1;
        let after = mark("41", &format!("![]({NEW}) ![]({SHOT})")).1;

        assert_eq!(before[0], after[1]);
    }

    #[test]
    fn text_beside_an_image_is_never_lost() {
        let shot = id(SHOT);
        for (body, expected) in [
            (
                format!("Use vec![0] here: ![]({SHOT})"),
                format!("Use vec![0] here: [image {shot}]"),
            ),
            (
                format!("It`s off ![]({SHOT})\n\nand it`s late"),
                format!("It`s off [image {shot}]\n\nand it`s late"),
            ),
            (
                format!("![]({SHOT}){{: open\nkeep this }}"),
                format!("[image {shot}]{{: open\nkeep this }}"),
            ),
            (
                format!(r"![shot \[v1]({SHOT}) and \\ more"),
                format!(r"[image {shot}] and \\ more"),
            ),
            (
                format!("~~~\nnever closed ![]({SHOT})"),
                format!("~~~\nnever closed [image {shot}]"),
            ),
            (
                format!("It took ~~~ long\n![]({SHOT})\n~~~"),
                format!("It took ~~~ long\n[image {shot}]\n~~~"),
            ),
        ] {
            assert_eq!(marked(&body), (expected, vec![SHOT.to_owned()]));
        }
    }

    #[test]
    fn other_images_and_text_stay_as_they_are() {
        for body in [
            "![logo](https://acme.test/images/logo.png)".to_owned(),
            "![](https://bitbucket.org/acme/shop?from=/images/)".into(),
            format!("Use vec![0] and [see]({SHOT})"),
            format!("Write `![]({SHOT})`, as in\n```\n![]({SHOT})\n```"),
            format!("As in\n  ~~~ md\n![]({SHOT})\n~~\n~~~~\nabove"),
            format!("![]({SHOT}\nfix this (now)"),
            "¡Listo! ![unfinished".into(),
            "![".repeat(50_000),
            "`!".repeat(50_001),
            "~~~a\n".repeat(50_000),
        ] {
            assert_eq!(marked(&body), (body.clone(), Vec::new()));
        }
    }

    #[test]
    fn a_cut_never_splits_an_id() {
        let body = format!("Look: ![]({SHOT}) and more");
        let shot = id(SHOT);

        assert_eq!(
            mark_and_cut("41", &body, 10),
            format!("Look: [image {shot}]… [cut]")
        );
        assert_eq!(mark_and_cut("41", &body, 4), "Look… [cut]");
        assert_eq!(
            mark_and_cut("41", &body, 500),
            format!("Look: [image {shot}] and more")
        );
    }
}
