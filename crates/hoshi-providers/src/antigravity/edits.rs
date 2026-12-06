//! The change each edit `agy` makes, as a diff at the lines it touched. `agy` reports old and
//! new text without a place, so where each part goes is read from the file before the edit.

use super::protocol::{CHUNK_KEYS, arguments, native_path};
use hoshi_core::{ProviderOutput, ToolDetail};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const DIFF_MAX_CHARS: usize = 60_000;
/// A larger file is not read to place an edit.
const READ_MAX_BYTES: u64 = 1024 * 1024;
const PATH_KEYS: [&str; 8] = [
    "Path",
    "TargetFile",
    "AbsolutePath",
    "FilePath",
    "path",
    "target_file",
    "file_path",
    "filePath",
];

/// A part of an edit: the line its old text starts on, before the edit, and both texts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    line: usize,
    old: String,
    new: String,
}

/// The edits at work, by call, each with its parts placed while the file was as before.
#[derive(Debug, Default)]
pub(super) struct Edits {
    placed: HashMap<String, Vec<Part>>,
}

impl Edits {
    /// Reads where an edit's parts go, once, while `agy` waits to make it. Relative paths are
    /// read from `cwd`.
    pub(super) fn before(&mut self, update: &Value, cwd: &str) {
        if update["kind"] != "edit"
            || matches!(update["status"].as_str(), Some("completed" | "failed"))
        {
            return;
        }
        let Some(id) = update["toolCallId"].as_str() else {
            return;
        };
        if self.placed.contains_key(id) {
            return;
        }
        if let Some(parts) = placed(update, cwd) {
            self.placed.insert(id.to_owned(), parts);
        }
    }

    /// `outputs` with the change a completed edit made.
    pub(super) fn after(&mut self, update: &Value, cwd: &str, outputs: &mut [ProviderOutput]) {
        if !matches!(update["status"].as_str(), Some("completed" | "failed")) {
            return;
        }
        let parts = update["toolCallId"]
            .as_str()
            .and_then(|id| self.placed.remove(id));
        let Some(change) = file_change(update, cwd, parts.as_deref()) else {
            return;
        };
        for output in outputs {
            if let ProviderOutput::ToolCallCompleted { detail, .. } = output
                && detail.is_none()
            {
                *detail = Some(change.clone());
            }
        }
    }
}

const TARGET_KEYS: [&str; 3] = ["TargetContent", "target_content", "Target"];
const REPLACEMENT_KEYS: [&str; 3] = ["ReplacementContent", "replacement_content", "Replacement"];

/// A chunk of an edit: the text it replaces, what it puts instead and the lines `agy` searches.
type Chunk = (String, String, Option<usize>, Option<usize>);

/// The parts an edit's arguments replace, each placed in the file as it is now; `None` when
/// any can't be told apart.
fn placed(update: &Value, cwd: &str) -> Option<Vec<Part>> {
    let input = &arguments(update);
    let path = PATH_KEYS
        .iter()
        .find_map(|key| input[key].as_str())
        .or_else(|| update["locations"][0]["path"].as_str())?;
    let field = |part: &Value, names: &[&str]| {
        names
            .iter()
            .find_map(|name| part[name].as_str().map(str::to_owned))
    };
    let line = |part: &Value, names: &[&str]| {
        names
            .iter()
            .find_map(|name| part[name].as_u64())
            .filter(|line| *line > 0)
            .map(|line| line as usize)
    };
    let start_line = |part: &Value| line(part, &["StartLine", "start_line"]);
    let end_line = |part: &Value| line(part, &["EndLine", "end_line"]);
    let chunks: Vec<Chunk> = match CHUNK_KEYS.iter().find_map(|key| input[key].as_array()) {
        Some(chunks) => chunks
            .iter()
            .map(|chunk| {
                Some((
                    field(chunk, &TARGET_KEYS)?,
                    field(chunk, &REPLACEMENT_KEYS)?,
                    start_line(chunk),
                    end_line(chunk),
                ))
            })
            .collect::<Option<_>>()?,
        None => vec![(
            field(input, &TARGET_KEYS)?,
            field(input, &REPLACEMENT_KEYS)?,
            start_line(input).or_else(|| line(&update["locations"][0], &["line"])),
            end_line(input),
        )],
    };
    let text = read(&resolve(cwd, path))?;
    let mut parts: Vec<Part> = chunks
        .into_iter()
        .map(|(old, new, from, to)| {
            let old = old.replace("\r\n", "\n");
            Some(Part {
                line: line_of(&text, &old, from, to)?,
                old,
                new: new.replace("\r\n", "\n"),
            })
        })
        .collect::<Option<_>>()?;
    parts.sort_by_key(|part| part.line);
    Some(parts)
}

/// `path` as `agy` names it, from `cwd` when relative.
fn resolve(cwd: &str, path: &str) -> PathBuf {
    Path::new(cwd).join(native_path(path))
}

/// A file small enough to place edits in, with `\n` line ends.
fn read(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > READ_MAX_BYTES {
        return None;
    }
    Some(std::fs::read_to_string(path).ok()?.replace("\r\n", "\n"))
}

/// The line `target` starts on in `text`: its only place starting from line `from` to `to`,
/// when it spans whole lines.
fn line_of(text: &str, target: &str, from: Option<usize>, to: Option<usize>) -> Option<usize> {
    if target.is_empty() {
        return None;
    }
    let (from, to) = (from.unwrap_or(1), to.unwrap_or(usize::MAX));
    let bytes = text.as_bytes();
    let (mut line, mut counted, mut start) = (1, 0, 0);
    let mut found = None;
    while let Some(offset) = text[start..].find(target) {
        let at = start + offset;
        start = at + text[at..].chars().next().map_or(1, char::len_utf8);
        line += text[counted..at].matches('\n').count();
        counted = at;
        if line > to {
            break;
        }
        if line < from {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let end = at + target.len();
        let whole = (at == 0 || bytes[at - 1] == b'\n')
            && (end == text.len() || target.ends_with('\n') || bytes[end] == b'\n');
        found = Some(whole.then_some(line));
    }
    found.flatten()
}

/// The change a completed edit made: its placed parts, else the old and new text it reports,
/// placed where the new text now is when that is one whole line; otherwise only counted.
fn file_change(update: &Value, cwd: &str, parts: Option<&[Part]>) -> Option<ToolDetail> {
    if update["status"] != "completed" || update["kind"] != "edit" {
        return None;
    }
    let block = update["content"]
        .as_array()?
        .iter()
        .find(|block| block["type"] == "diff")?;
    let path = native_path(block["path"].as_str()?);
    let reported;
    let parts = match parts {
        Some(parts) => parts,
        None => {
            let old = block["oldText"]
                .as_str()
                .unwrap_or_default()
                .replace("\r\n", "\n");
            let new = block["newText"]
                .as_str()
                .unwrap_or_default()
                .replace("\r\n", "\n");
            let line = match read(&resolve(cwd, &path)) {
                Some(now) if now != new => line_of(&now, &new, None, None),
                _ => (old.is_empty() && !new.is_empty()).then_some(1),
            };
            let Some(line) = line else {
                return Some(ToolDetail::FileChange {
                    path,
                    additions: new.lines().count() as u32,
                    deletions: old.lines().count() as u32,
                    diff: None,
                });
            };
            reported = [Part { line, old, new }];
            &reported
        }
    };
    let (mut diff, mut additions, mut deletions, mut shift) = (String::new(), 0, 0, 0i64);
    for part in parts {
        let removed: Vec<&str> = part.old.lines().collect();
        let added: Vec<&str> = part.new.lines().collect();
        let new_start = (part.line as i64 + shift).max(1);
        diff.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            if removed.is_empty() { 0 } else { part.line },
            removed.len(),
            new_start,
            added.len()
        ));
        for line in &removed {
            diff.push_str(&format!("-{line}\n"));
        }
        for line in &added {
            diff.push_str(&format!("+{line}\n"));
        }
        additions += added.len() as u32;
        deletions += removed.len() as u32;
        shift += added.len() as i64 - removed.len() as i64;
    }
    Some(ToolDetail::FileChange {
        path,
        additions,
        deletions,
        diff: Some(crate::truncate(&diff, DIFF_MAX_CHARS)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(name: &str, text: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("hoshi-agy-edit-{name}-{}", std::process::id()));
        std::fs::write(&path, text).unwrap();
        path
    }

    fn edit(path: &std::path::Path, status: &str, input: Value) -> Value {
        let mut input = input;
        input["Path"] = json!(path.to_string_lossy());
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "name": "edit_file",
            "kind": "edit",
            "status": status,
            "rawInput": input,
            "content": [{
                "type": "diff",
                "path": path.to_string_lossy(),
                "oldText": input["Target"],
                "newText": input["Replacement"],
            }],
        })
    }

    fn diff(outputs: &[ProviderOutput]) -> String {
        match &outputs[0] {
            ProviderOutput::ToolCallCompleted {
                detail:
                    Some(ToolDetail::FileChange {
                        diff: Some(diff), ..
                    }),
                ..
            } => diff.clone(),
            output => panic!("expected a change, got {output:?}"),
        }
    }

    fn completed() -> Vec<ProviderOutput> {
        vec![ProviderOutput::ToolCallCompleted {
            item_id: "call-1".into(),
            output: String::new(),
            is_error: false,
            detail: None,
        }]
    }

    const CWD: &str = "/home/dev/project";

    #[test]
    fn an_edit_shows_where_its_old_text_was_before_the_edit() {
        let path = file("place", "let x = 2;\nlet x = 1;\nfn b() {}\n");
        let input = json!({ "Target": "let x = 1;\n", "Replacement": "let x = 2;\n" });
        let mut edits = Edits::default();
        for status in ["pending", "in_progress"] {
            let update = edit(&path, status, input.clone());
            edits.before(&update, CWD);
            edits.after(&update, CWD, &mut []);
        }
        std::fs::write(&path, "let x = 2;\nlet x = 2;\nfn b() {}\n").unwrap();
        let mut outputs = completed();
        let update = edit(&path, "completed", input);
        edits.before(&update, CWD);
        edits.after(&update, CWD, &mut outputs);
        assert_eq!(
            diff(&outputs),
            "@@ -2,1 +2,1 @@\n-let x = 1;\n+let x = 2;\n"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_relative_path_is_read_from_the_threads_folder() {
        let path = file("relative", "a\nb\n");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let cwd = path.parent().unwrap().to_string_lossy().into_owned();
        let update = json!({ "rawInput": {
            "TargetFile": name, "TargetContent": "b\n", "ReplacementContent": "c\n",
        } });
        assert_eq!(placed(&update, &cwd).map(|parts| parts[0].line), Some(2));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_edit_reported_without_its_place_is_found_in_a_crlf_file() {
        let path = file("crlf", "a\r\nb\r\nc\r\n");
        let update = json!({
            "status": "completed", "kind": "edit",
            "content": [{
                "type": "diff", "path": path.to_string_lossy(),
                "oldText": "x\r\n", "newText": "b\r\nc\r\n",
            }],
        });
        let Some(ToolDetail::FileChange { diff, .. }) = file_change(&update, CWD, None) else {
            panic!("a change");
        };
        assert_eq!(diff.unwrap(), "@@ -2,1 +2,2 @@\n-x\n+b\n+c\n");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn chunks_go_at_their_own_lines_and_shift_the_ones_after() {
        let path = file("chunks", "a\nb\nc\nb\n");
        let input = json!({ "ReplacementChunks": [
            { "TargetContent": "b\n", "ReplacementContent": "B\n", "StartLine": 3 },
            { "TargetContent": "a\n", "ReplacementContent": "x\ny\n" },
        ] });
        let parts = placed(
            &json!({ "rawInput": {
                "Path": path.to_string_lossy(),
                "ReplacementChunks": input["ReplacementChunks"],
            } }),
            CWD,
        )
        .unwrap();
        assert_eq!(
            parts.iter().map(|part| part.line).collect::<Vec<_>>(),
            [1, 4]
        );
        let update = json!({
            "status": "completed", "kind": "edit",
            "content": [{ "type": "diff", "path": path.to_string_lossy() }],
        });
        let Some(ToolDetail::FileChange {
            diff,
            additions,
            deletions,
            ..
        }) = file_change(&update, CWD, Some(&parts))
        else {
            panic!("a change");
        };
        assert_eq!(
            diff.unwrap(),
            "@@ -1,1 +1,2 @@\n-a\n+x\n+y\n@@ -4,1 +5,1 @@\n-b\n+B\n"
        );
        assert_eq!((additions, deletions), (3, 2));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_part_is_placed_only_at_its_one_whole_line_match_in_range() {
        assert_eq!(line_of("b\nb\n", "b\n", None, None), None);
        assert_eq!(line_of("b\nb\n", "b\n", Some(2), None), Some(2));
        assert_eq!(line_of("b\nb\nb\n", "b\n", Some(2), Some(2)), Some(2));
        assert_eq!(line_of("a\nb\nb\n", "b\n", Some(1), Some(3)), None);
        assert_eq!(line_of("ab\nb\n", "b\n", Some(2), None), Some(2));
        assert_eq!(line_of("let x = 100;\n", "let x = 1", None, None), None);
        assert_eq!(line_of("a\nlet x = 1\n", "let x = 1", None, None), Some(2));
    }

    #[test]
    fn a_single_part_searches_from_the_line_agy_reports() {
        let path = file("location", "b\nb\n");
        let update = json!({
            "locations": [{ "path": path.to_string_lossy(), "line": 2 }],
            "rawInput": { "TargetContent": "b\n", "ReplacementContent": "c\n" },
        });
        assert_eq!(placed(&update, CWD).map(|parts| parts[0].line), Some(2));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_edit_with_an_unknown_place_keeps_its_counts_without_a_position() {
        let path = file(
            "unknown", "a
b
b
c
",
        );
        let update = json!({
            "status": "completed", "kind": "edit",
            "content": [{
                "type": "diff", "path": path.to_string_lossy(),
                "oldText": "x
y
", "newText": "",
            }],
        });
        let Some(ToolDetail::FileChange {
            diff,
            additions,
            deletions,
            ..
        }) = file_change(&update, CWD, None)
        else {
            panic!("a change");
        };
        assert_eq!((diff, additions, deletions), (None, 0, 2));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn arguments_and_chunks_place_as_the_tool_shows_them() {
        let path = file(
            "args", "a
b
a
",
        );
        let update = json!({ "args": {
            "Path": path.to_string_lossy(),
            "Edits": [
                { "Target": "b
", "Replacement": "a
" },
                { "Target": "a
", "Replacement": "c
", "StartLine": 3 },
            ],
        } });
        assert_eq!(
            placed(&update, CWD)
                .map(|parts| parts.iter().map(|part| part.line).collect::<Vec<_>>()),
            Some(vec![2, 3])
        );
        let _ = std::fs::remove_file(path);
    }
}
