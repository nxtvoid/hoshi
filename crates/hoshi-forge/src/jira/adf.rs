//! Jira's rich text (Atlassian Document Format) to and from Markdown. Reading keeps what
//! Markdown can say; writing makes only nodes Jira takes where they stand, as it refuses a
//! whole document over one bad node.

use markdown::mdast::{self, Node};
use markdown::{ParseOptions, to_mdast};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// A destination no document has, naming the attachment a picture shows; see
/// [`super::Jira::issue`].
pub const ATTACHMENT_SCHEME: &str = "jira-attachment:";

fn kind(node: &Value) -> &str {
    node["type"].as_str().unwrap_or_default()
}

fn children(node: &Value) -> &[Value] {
    node["content"].as_array().map_or(&[], Vec::as_slice)
}

fn attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node["attrs"][key].as_str().filter(|text| !text.is_empty())
}

/// Markdown for a description or a comment; empty for none.
pub fn to_markdown(document: &Value) -> String {
    match document {
        Value::String(text) => text.clone(),
        document => blocks(children(document), "\n\n"),
    }
}

fn blocks(nodes: &[Value], separator: &str) -> String {
    nodes
        .iter()
        .map(block)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

fn block(node: &Value) -> String {
    match kind(node) {
        "paragraph" => escape_line_starts(&inlines(node)),
        "heading" => {
            let level = node["attrs"]["level"].as_u64().unwrap_or(1).clamp(1, 6);
            format!("{} {}", "#".repeat(level as usize), inlines(node))
        }
        "bulletList" => list(node, |_| "- ".into()),
        "orderedList" => {
            let start = node["attrs"]["order"].as_u64().unwrap_or(1) as usize;
            list(node, |index| format!("{}. ", start + index))
        }
        "taskList" => children(node)
            .iter()
            .map(|item| {
                if kind(item) == "taskList" {
                    return indent(&block(item), "  ");
                }
                let done = item["attrs"]["state"] == "DONE";
                format!("- [{}] {}", if done { "x" } else { " " }, inlines(item))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "codeBlock" => {
            let code: String = children(node)
                .iter()
                .filter_map(|child| child["text"].as_str())
                .collect();
            let fence = "`".repeat(longest_run(&code, '`').max(2) + 1);
            let language = attr(node, "language").unwrap_or_default();
            format!("{fence}{language}\n{code}\n{fence}")
        }
        "blockquote" | "panel" => indent(&blocks(children(node), "\n\n"), "> "),
        "rule" => "---".into(),
        "expand" | "nestedExpand" => {
            let body = blocks(children(node), "\n\n");
            match attr(node, "title") {
                Some(title) => format!("**{}**\n\n{body}", escape(title)),
                None => body,
            }
        }
        "table" => table(node),
        "mediaSingle" | "mediaGroup" => children(node)
            .iter()
            .map(media)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        "blockCard" | "embedCard" => attr(node, "url").unwrap_or_default().to_owned(),
        _ if node["content"].is_array() => blocks(children(node), "\n\n"),
        _ => inline(node),
    }
}

/// A picture names its file in `alt`, the only thing that ties it to an attachment.
fn media(node: &Value) -> String {
    if let Some(url) = attr(node, "url") {
        return format!("![]({url})");
    }
    match attr(node, "alt") {
        Some(name) => {
            let target: String = name
                .bytes()
                .map(|byte| match byte {
                    b if b.is_ascii_alphanumeric() || b"-_.".contains(&b) => {
                        char::from(b).to_string()
                    }
                    b => format!("%{b:02X}"),
                })
                .collect();
            format!("![{}]({ATTACHMENT_SCHEME}{target})", escape(name))
        }
        None => String::new(),
    }
}

/// The ids of the files `document` shows without the name of one, by `is_file`.
pub fn nameless_media(
    document: &Value,
    is_file: &impl Fn(&str) -> bool,
    found: &mut HashSet<String>,
) {
    if matches!(kind(document), "media" | "mediaInline")
        && let Some(id) = attr(document, "id")
        && !attr(document, "alt").is_some_and(is_file)
    {
        found.insert(id.to_owned());
    }
    for child in children(document) {
        nameless_media(child, is_file, found);
    }
}

/// Writes the name of each file in `names`, by id, where `document` shows it.
pub fn name_media(document: &mut Value, names: &HashMap<String, String>) {
    if matches!(kind(document), "media" | "mediaInline")
        && let Some(name) = attr(document, "id").and_then(|id| names.get(id))
    {
        document["attrs"]["alt"] = json!(name);
    }
    if let Some(children) = document["content"].as_array_mut() {
        for child in children {
            name_media(child, names);
        }
    }
}

fn inlines(node: &Value) -> String {
    children(node).iter().map(inline).collect()
}

fn inline(node: &Value) -> String {
    match kind(node) {
        "text" => marked(node),
        "hardBreak" => "\\\n".into(),
        "mention" => {
            let name = attr(node, "text").unwrap_or("@?");
            escape(name)
        }
        "emoji" => attr(node, "text")
            .or_else(|| attr(node, "shortName"))
            .unwrap_or_default()
            .to_owned(),
        "inlineCard" => attr(node, "url").unwrap_or_default().to_owned(),
        "status" => escape(attr(node, "text").unwrap_or_default()),
        "date" => node["attrs"]["timestamp"]
            .as_str()
            .and_then(|millis| millis.parse::<i64>().ok())
            .map(day)
            .unwrap_or_default(),
        "media" | "mediaInline" => media(node),
        _ => inlines(node),
    }
}

/// `2026-12-24` for a moment in Unix milliseconds, in UTC as Jira keeps dates.
fn day(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn marks(node: &Value) -> &[Value] {
    node["marks"].as_array().map_or(&[], Vec::as_slice)
}

fn marked(node: &Value) -> String {
    let raw = node["text"].as_str().unwrap_or_default();
    let link = marks(node)
        .iter()
        .find(|mark| kind(mark) == "link")
        .and_then(|mark| attr(mark, "href"));
    let linked = |text: String| match link {
        Some(href) => {
            let safe = href
                .replace(' ', "%20")
                .replace('(', "%28")
                .replace(')', "%29");
            format!("[{text}]({safe})")
        }
        None => text,
    };
    if marks(node).iter().any(|mark| kind(mark) == "code") {
        let ticks = "`".repeat(longest_run(raw, '`') + 1);
        let pad = if raw.starts_with('`') || raw.ends_with('`') {
            " "
        } else {
            ""
        };
        return linked(format!("{ticks}{pad}{raw}{pad}{ticks}"));
    }
    // A mark beside a space doesn't close, so the spaces stay outside.
    let core = raw.trim();
    if core.is_empty() {
        return raw.to_owned();
    }
    let start = raw.len() - raw.trim_start().len();
    let (before, after) = (&raw[..start], &raw[start + core.len()..]);
    let mut text = escape(core);
    for mark in marks(node) {
        let sign = match kind(mark) {
            "strong" => "**",
            "em" => "*",
            "strike" => "~~",
            _ => continue,
        };
        text = format!("{sign}{text}{sign}");
    }
    format!("{before}{}{after}", linked(text))
}

fn longest_run(text: &str, of: char) -> usize {
    text.split(|c| c != of).map(str::len).max().unwrap_or(0)
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        let inside_word = previous.is_some_and(char::is_alphanumeric)
            && rest.peek().copied().is_some_and(char::is_alphanumeric);
        if matches!(c, '\\' | '`' | '*' | '~' | '[' | ']' | '<') || (c == '_' && !inside_word) {
            escaped.push('\\');
        }
        escaped.push(c);
        previous = Some(c);
    }
    escaped
}

/// Keeps a paragraph's line from reading as a heading, a quote or a list.
fn escape_line_starts(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let body = line.trim_start();
            let lead = &line[..line.len() - body.len()];
            let digits = body.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && body[digits..].starts_with(['.', ')']) {
                return format!("{lead}{}\\{}", &body[..digits], &body[digits..]);
            }
            if body.starts_with(['#', '>', '+', '=', '-']) {
                return format!("{lead}\\{body}");
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn indent(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                prefix.trim_end().to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list(node: &Value, marker: impl Fn(usize) -> String) -> String {
    children(node)
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let marker = marker(index);
            let mut body = String::new();
            for child in children(item) {
                let text = block(child);
                if !body.is_empty() {
                    let loose = matches!(kind(child), "paragraph" | "orderedList");
                    body.push_str(if loose { "\n\n" } else { "\n" });
                }
                body.push_str(&text);
            }
            let hang = " ".repeat(marker.len());
            format!(
                "{marker}{}",
                &indent(&format!("{hang}{body}"), &hang)[hang.len() * 2..]
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .iter()
        .map(|row| {
            children(row)
                .iter()
                .map(|cell| {
                    blocks(children(cell), " ")
                        .replace("\\\n", " ")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .collect();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let line = |cells: &[String]| {
        let mut cells = cells.to_vec();
        cells.resize(width, String::new());
        format!("| {} |", cells.join(" | "))
    };
    let Some((head, rest)) = rows.split_first().filter(|_| width > 0) else {
        return String::new();
    };
    let mut lines = vec![line(head), line(&vec!["---".to_owned(); width])];
    lines.extend(rest.iter().map(|row| line(row)));
    lines.join("\n")
}

/// Whether [`from_markdown`] would lose part of `document` as [`to_markdown`] reads it.
pub fn is_lossy(document: &Value) -> bool {
    loses(document, false)
}

/// `nested` as in [`to_blocks`], which then writes less.
fn loses(document: &Value, nested: bool) -> bool {
    let writable = match kind(document) {
        "" | "doc" | "paragraph" | "text" | "bulletList" | "orderedList" | "listItem"
        | "codeBlock" | "hardBreak" | "tableRow" | "taskItem" => true,
        "heading" | "blockquote" | "rule" | "table" => !nested,
        "taskList" if nested => false,
        "taskList" => children(document)
            .iter()
            .all(|child| kind(child) == "taskItem"),
        "tableHeader" | "tableCell" => {
            let merged = |span: &str| document["attrs"][span].as_u64().unwrap_or(1) > 1;
            let one_line = match children(document) {
                [] => true,
                [only] => {
                    kind(only) == "paragraph"
                        && children(only).iter().all(|leaf| kind(leaf) != "hardBreak")
                }
                _ => false,
            };
            one_line && !merged("colspan") && !merged("rowspan")
        }
        _ => false,
    };
    let marks_kept = marks(document)
        .iter()
        .all(|mark| matches!(kind(mark), "link" | "code" | "strong" | "em" | "strike"));
    // Markdown writes a table's first row as its heads, and no other.
    let heads_first = kind(document) != "table"
        || children(document).iter().enumerate().all(|(index, row)| {
            children(row)
                .iter()
                .all(|cell| (kind(cell) == "tableHeader") == (index == 0))
        });
    let nested = nested || matches!(kind(document), "listItem" | "blockquote");
    !writable
        || !marks_kept
        || !heads_first
        || children(document).iter().any(|child| loses(child, nested))
}

/// The document Jira keeps for `text`, in Markdown.
pub fn from_markdown(text: &str) -> Value {
    let content = match to_mdast(text, &ParseOptions::gfm()) {
        Ok(mut document) => {
            let mut targets = HashMap::new();
            definitions(&document, &mut targets);
            resolve(&mut document, &targets);
            to_blocks(&document, false)
        }
        _ => vec![paragraph(words(text, &[]))],
    };
    json!({ "version": 1, "type": "doc", "content": content })
}

/// Where the references of a text point, by identifier; the first definition of one counts.
fn definitions(node: &Node, targets: &mut HashMap<String, String>) {
    if let Node::Definition(definition) = node {
        targets
            .entry(definition.identifier.clone())
            .or_insert_with(|| definition.url.clone());
    }
    for child in node.children().into_iter().flatten() {
        definitions(child, targets);
    }
}

/// Turns the links and images that name a definition into ones with its address.
fn resolve(node: &mut Node, targets: &HashMap<String, String>) {
    let target = |identifier: &str| targets.get(identifier).cloned().unwrap_or_default();
    match node {
        Node::LinkReference(link) => {
            *node = Node::Link(mdast::Link {
                url: target(&link.identifier),
                children: std::mem::take(&mut link.children),
                position: link.position.take(),
                title: None,
            });
        }
        Node::ImageReference(image) => {
            *node = Node::Image(mdast::Image {
                url: target(&image.identifier),
                alt: std::mem::take(&mut image.alt),
                position: image.position.take(),
                title: None,
            });
        }
        _ => {}
    }
    for child in node.children_mut().into_iter().flatten() {
        resolve(child, targets);
    }
}

fn paragraph(content: Vec<Value>) -> Value {
    json!({ "type": "paragraph", "content": content })
}

/// Jira takes no empty text, and beside code only a link.
fn words(text: &str, marks: &[Value]) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    let code = marks.iter().any(|mark| kind(mark) == "code");
    let mut kept: Vec<&Value> = Vec::new();
    for mark in marks {
        let repeated = kept.iter().any(|each| kind(each) == kind(mark));
        if !repeated && (!code || matches!(kind(mark), "code" | "link")) {
            kept.push(mark);
        }
    }
    let mut node = json!({ "type": "text", "text": text });
    if !kept.is_empty() {
        node["marks"] = json!(kept);
    }
    vec![node]
}

fn to_inlines(nodes: &[Node], marks: &[Value]) -> Vec<Value> {
    nodes
        .iter()
        .flat_map(|node| to_inline(node, marks))
        .collect()
}

fn to_inline(node: &Node, marks: &[Value]) -> Vec<Value> {
    let with = |mark: Value| {
        let mut marks = marks.to_vec();
        marks.push(mark);
        marks
    };
    let link = |url: &str| with(json!({ "type": "link", "attrs": { "href": url } }));
    match node {
        // A line break in the source is only a space, as Markdown reads it.
        Node::Text(text) => words(&text.value.replace('\n', " "), marks),
        Node::Html(html) => words(&html.value, marks),
        Node::InlineCode(code) => words(&code.value, &with(json!({ "type": "code" }))),
        Node::Strong(strong) => to_inlines(&strong.children, &with(json!({ "type": "strong" }))),
        Node::Emphasis(em) => to_inlines(&em.children, &with(json!({ "type": "em" }))),
        Node::Delete(gone) => to_inlines(&gone.children, &with(json!({ "type": "strike" }))),
        Node::Link(to) => to_inlines(&to.children, &link(&to.url)),
        Node::Image(image) => {
            let shown = if image.alt.is_empty() {
                &image.url
            } else {
                &image.alt
            };
            words(shown, &link(&image.url))
        }
        Node::Break(_) => vec![json!({ "type": "hardBreak" })],
        node => node
            .children()
            .map(|children| to_inlines(children, marks))
            .unwrap_or_default(),
    }
}

/// `nested` inside a list item or a quote, where Jira takes only text, lists and code.
fn to_blocks(node: &Node, nested: bool) -> Vec<Value> {
    match node {
        Node::Paragraph(text) => vec![paragraph(to_inlines(&text.children, &[]))],
        Node::Heading(heading) => {
            let content = to_inlines(&heading.children, &[]);
            if nested {
                vec![paragraph(content)]
            } else {
                vec![json!({
                    "type": "heading",
                    "attrs": { "level": heading.depth },
                    "content": content,
                })]
            }
        }
        Node::Code(code) => {
            let mut block = json!({ "type": "codeBlock", "content": words(&code.value, &[]) });
            if let Some(language) = &code.lang {
                block["attrs"] = json!({ "language": language });
            }
            vec![block]
        }
        Node::ThematicBreak(_) if !nested => vec![json!({ "type": "rule" })],
        Node::ThematicBreak(_) | Node::Definition(_) => Vec::new(),
        Node::Blockquote(quote) => {
            let content: Vec<Value> = quote
                .children
                .iter()
                .flat_map(|child| to_blocks(child, true))
                .collect();
            if nested || content.is_empty() {
                content
            } else {
                vec![json!({ "type": "blockquote", "content": content })]
            }
        }
        Node::List(list) => vec![to_list(list, nested)],
        Node::Table(table) => to_table(table, nested),
        Node::Html(html) => vec![paragraph(words(&html.value, &[]))],
        node => node
            .children()
            .map(|children| {
                children
                    .iter()
                    .flat_map(|child| to_blocks(child, nested))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Unique in its document, as Jira asks of a task's id.
fn task_id(position: Option<&markdown::unist::Position>) -> String {
    format!(
        "task-{}",
        position.map_or(0, |position| position.start.offset)
    )
}

fn to_list(list: &mdast::List, nested: bool) -> Value {
    let items: Vec<&mdast::ListItem> = list
        .children
        .iter()
        .filter_map(|item| match item {
            Node::ListItem(item) => Some(item),
            _ => None,
        })
        .collect();
    let is_checklist = !nested
        && !list.ordered
        && items.iter().all(|item| {
            item.checked.is_some() && matches!(item.children.as_slice(), [Node::Paragraph(_)])
        });
    if is_checklist {
        let tasks: Vec<Value> = items
            .iter()
            .map(|item| {
                let text = item
                    .children
                    .first()
                    .and_then(Node::children)
                    .map(|children| to_inlines(children, &[]))
                    .unwrap_or_default();
                let state = if item.checked == Some(true) {
                    "DONE"
                } else {
                    "TODO"
                };
                json!({
                    "type": "taskItem",
                    "attrs": { "localId": task_id(item.position.as_ref()), "state": state },
                    "content": text,
                })
            })
            .collect();
        let id = format!("list-{}", task_id(list.position.as_ref()));
        return json!({ "type": "taskList", "attrs": { "localId": id }, "content": tasks });
    }
    let content: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut content: Vec<Value> = item
                .children
                .iter()
                .flat_map(|child| to_blocks(child, true))
                .collect();
            let lead = match item.checked {
                Some(true) => "[x] ",
                Some(false) => "[ ] ",
                None => "",
            };
            // An item has to open with a paragraph.
            if content
                .first()
                .is_none_or(|first| kind(first) != "paragraph")
            {
                content.insert(0, paragraph(words(lead, &[])));
            } else if !lead.is_empty()
                && let Some(text) = content[0]["content"].as_array_mut()
            {
                text.splice(0..0, words(lead, &[]));
            }
            json!({ "type": "listItem", "content": content })
        })
        .collect();
    let mut node = json!({
        "type": if list.ordered { "orderedList" } else { "bulletList" },
        "content": content,
    });
    if let Some(start) = list.start.filter(|start| list.ordered && *start != 1) {
        node["attrs"] = json!({ "order": start });
    }
    node
}

fn to_table(table: &mdast::Table, nested: bool) -> Vec<Value> {
    let rows: Vec<Vec<Value>> = table
        .children
        .iter()
        .map(|row| {
            row.children()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|cell| {
                    let children = cell.children().map(Vec::as_slice).unwrap_or_default();
                    paragraph(to_inlines(children, &[]))
                })
                .collect()
        })
        .collect();
    if nested {
        return rows.into_iter().flatten().collect();
    }
    let rows: Vec<Value> = rows
        .into_iter()
        .enumerate()
        .map(|(index, cells)| {
            let kind = if index == 0 {
                "tableHeader"
            } else {
                "tableCell"
            };
            let cells: Vec<Value> = cells
                .into_iter()
                .map(|cell| json!({ "type": kind, "content": [cell] }))
                .collect();
            json!({ "type": "tableRow", "content": cells })
        })
        .collect();
    vec![json!({ "type": "table", "content": rows })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(text: &str) -> String {
        let document = from_markdown(text);
        assert!(!is_lossy(&document), "{document}");
        to_markdown(&document)
    }

    #[test]
    fn what_markdown_says_survives_the_trip() {
        for text in [
            "# Steps\n\nOpen *the* **page** and ~~wait~~ run `npm test`.",
            "- one\n- two\n  - nested\n- three",
            "3. three\n4. four",
            "- [x] done\n- [ ] left",
            "> quoted\n>\n> twice",
            "```rust\nfn main() {}\n```",
            "| a | b |\n| --- | --- |\n| 1 | 2 |",
            "See [the docs](https://example.com/a).\n\n---",
        ] {
            assert_eq!(round(text), text);
        }
    }

    #[test]
    fn references_go_where_their_definitions_point() {
        assert_eq!(
            round(
                "See [the docs][Ref] and ![diagram][pic].\n\n> [ref]\n\n[ref]: https://example.com/a\n[pic]: https://example.com/b.png"
            ),
            "See [the docs](https://example.com/a) and [diagram](https://example.com/b.png).\n\n> [ref](https://example.com/a)"
        );
    }

    #[test]
    fn text_that_looks_like_markdown_stays_text() {
        let said = |text: &str| {
            to_markdown(&json!({ "type": "doc", "content": [paragraph(words(text, &[]))] }))
        };
        assert_eq!(said("- not a list"), "\\- not a list");
        assert_eq!(said("1. nor this"), "1\\. nor this");
        assert_eq!(said("a*b snake_case _x_"), "a\\*b snake_case \\_x\\_");
        for text in ["- not a list", "2) nor this", "a*b* [c](d) `e`"] {
            assert_eq!(
                from_markdown(&said(text))["content"][0]["content"][0]["text"],
                text
            );
        }
    }

    #[test]
    fn jiras_own_nodes_read_as_text_and_lock_the_document() {
        let document = json!({ "type": "doc", "content": [
            { "type": "paragraph", "content": [
                { "type": "mention", "attrs": { "id": "1", "text": "@Ana Lee" } },
                { "type": "text", "text": " by " },
                { "type": "date", "attrs": { "timestamp": "1798070400000" } }
            ] },
            { "type": "panel", "attrs": { "panelType": "info" }, "content": [
                paragraph(words("Careful", &[]))
            ] },
            { "type": "mediaSingle", "content": [
                { "type": "media", "attrs": { "id": "u", "alt": "shot 1.png", "type": "file" } }
            ] }
        ] });
        assert_eq!(
            to_markdown(&document),
            "@Ana Lee by 2026-12-24\n\n> Careful\n\n![shot 1.png](jira-attachment:shot%201.png)"
        );
        assert!(is_lossy(&document));
        assert_eq!(to_markdown(&Value::Null), "");
        assert!(!is_lossy(&Value::Null));
        let inside = |outer: &str, block: Value| {
            let item = json!({ "type": outer, "content": [paragraph(words("One", &[])), block] });
            match outer {
                "listItem" => json!({ "type": "bulletList", "content": [item] }),
                _ => item,
            }
        };
        let blocks = [
            "- [x] done",
            "# Title",
            "> quote",
            "---",
            "| a |\n| --- |\n| 1 |",
        ];
        for text in blocks {
            let block = from_markdown(text)["content"][0].clone();
            assert!(!is_lossy(&block), "{text}");
            for outer in ["listItem", "blockquote"] {
                assert!(is_lossy(&inside(outer, block.clone())), "{text} in {outer}");
            }
        }
    }

    #[test]
    fn a_document_holds_only_what_jira_takes_where_it_stands() {
        let document = from_markdown("- # Title\n- > quote\n- ```\n  code\n  ```\n- [ ] a\n\n  b");
        let items = children(&document["content"][0]);
        for item in items {
            assert_eq!(kind(&children(item)[0]), "paragraph", "{item}");
        }
        assert_eq!(kind(&document["content"][0]), "bulletList");
        let code = from_markdown("**`bold code`**");
        let marks = &code["content"][0]["content"][0]["marks"];
        assert_eq!(marks, &json!([{ "type": "code" }]));
    }
}
