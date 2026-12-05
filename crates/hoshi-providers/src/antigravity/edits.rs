//! The change each edit `agy` makes, as a diff at the lines it touched. `agy` reports old and
//! new text without a place, so where each part goes is read from the file before the edit.

use super::protocol::native_path;
use hoshi_core::{ProviderOutput, ToolDetail};
use serde_json::Value;
use std::collections::HashMap;

const DIFF_MAX_CHARS: usize = 60_000;
/// A larger file is not read to place an edit.
const READ_MAX_BYTES: u64 = 1024 * 1024;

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
    /// Reads where an edit's parts go, once, while `agy` waits to make it.
    pub(super) fn before(&mut self, update: &Value) {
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
        if let Some(parts) = placed(&update["rawInput"]) {
            self.placed.insert(id.to_owned(), parts);
        }
    }

    /// `outputs` with the change a completed edit made.
    pub(super) fn after(&mut self, update: &Value, outputs: &mut [ProviderOutput]) {
        let parts = update["toolCallId"]
            .as_str()
            .and_then(|id| self.placed.remove(id));
        let Some(change) = file_change(update, parts.as_deref()) else {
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

/// The parts an edit's arguments replace, each placed in the file as it is now; `None` when
/// any can't be told apart.
fn placed(input: &Value) -> Option<Vec<Part>> {
    let path = ["Path", "TargetFile", "path", "target_file"]
        .iter()
        .find_map(|key| input[key].as_str())?;
    let field = |part: &Value, names: &[&str]| {
        names
            .iter()
            .find_map(|name| part[name].as_str().map(str::to_owned))
    };
    let start_line = |part: &Value| {
        ["StartLine", "start_line"]
            .iter()
            .find_map(|name| part[name].as_u64())
            .map(|line| line as usize)
    };
    let chunks: Vec<(String, String, Option<usize>)> = match input["ReplacementChunks"]
        .as_array()
        .or_else(|| input["replacement_chunks"].as_array())
    {
        Some(chunks) => chunks
            .iter()
            .map(|chunk| {
                Some((
                    field(chunk, &["TargetContent", "target_content"])?,
                    field(chunk, &["ReplacementContent", "replacement_content"])?,
                    start_line(chunk),
                ))
            })
            .collect::<Option<_>>()?,
        None => vec![(
            field(input, &["Target", "TargetContent", "target_content"])?,
            field(
                input,
                &["Replacement", "ReplacementContent", "replacement_content"],
            )?,
            start_line(input),
        )],
    };
    let path = std::path::PathBuf::from(native_path(path));
    if std::fs::metadata(&path).ok()?.len() > READ_MAX_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?.replace("\r\n", "\n");
    let mut parts: Vec<Part> = chunks
        .into_iter()
        .map(|(old, new, hint)| {
            let old = old.replace("\r\n", "\n");
            Some(Part {
                line: line_of(&text, &old, hint)?,
                old,
                new: new.replace("\r\n", "\n"),
            })
        })
        .collect::<Option<_>>()?;
    parts.sort_by_key(|part| part.line);
    Some(parts)
}

/// The line `target` starts on in `text`, from the start of a line: its only place, else the
/// one at `hint`.
fn line_of(text: &str, target: &str, hint: Option<usize>) -> Option<usize> {
    if target.is_empty() {
        return None;
    }
    let lines: Vec<usize> = text
        .match_indices(target)
        .filter(|(at, _)| *at == 0 || text.as_bytes()[at - 1] == b'\n')
        .map(|(at, _)| text[..at].matches('\n').count() + 1)
        .collect();
    match lines.as_slice() {
        [line] => Some(*line),
        _ => hint.filter(|hint| lines.contains(hint)),
    }
}

/// The change a completed edit made: its placed parts, else the old and new text it reports,
/// placed where the new text now is.
fn file_change(update: &Value, parts: Option<&[Part]>) -> Option<ToolDetail> {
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
            let old = block["oldText"].as_str().unwrap_or_default();
            let new = block["newText"].as_str().unwrap_or_default();
            let line = std::fs::read_to_string(&path)
                .ok()
                .and_then(|now| {
                    let at = now.find(new).filter(|_| !new.is_empty())?;
                    Some(now[..at].matches('\n').count() + 1)
                })
                .unwrap_or(1);
            reported = [Part {
                line,
                old: old.to_owned(),
                new: new.to_owned(),
            }];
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

    #[test]
    fn an_edit_shows_where_its_old_text_was_before_the_edit() {
        let path = file("place", "fn a() {}\nlet x = 1;\nfn b() {}\n");
        let input = json!({ "Target": "let x = 1;\n", "Replacement": "fn b() {}\nlet x = 2;\n" });
        let mut edits = Edits::default();
        edits.before(&edit(&path, "pending", input.clone()));
        std::fs::write(&path, "fn a() {}\nfn b() {}\nlet x = 2;\nfn b() {}\n").unwrap();
        let mut outputs = completed();
        edits.after(&edit(&path, "completed", input), &mut outputs);
        assert_eq!(
            diff(&outputs),
            "@@ -2,1 +2,2 @@\n-let x = 1;\n+fn b() {}\n+let x = 2;\n"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn chunks_go_at_their_own_lines_and_shift_the_ones_after() {
        let path = file("chunks", "a\nb\nc\nb\n");
        let input = json!({ "ReplacementChunks": [
            { "TargetContent": "b\n", "ReplacementContent": "B\n", "StartLine": 4 },
            { "TargetContent": "a\n", "ReplacementContent": "x\ny\n" },
        ] });
        let parts = placed(&{
            let mut input = input;
            input["Path"] = json!(path.to_string_lossy());
            input
        })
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
        }) = file_change(&update, Some(&parts))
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
    fn a_part_found_twice_without_a_line_is_not_placed() {
        assert_eq!(line_of("b\nb\n", "b\n", None), None);
        assert_eq!(line_of("b\nb\n", "b\n", Some(2)), Some(2));
        assert_eq!(line_of("ab\nb\n", "b\n", None), Some(2));
    }
}
