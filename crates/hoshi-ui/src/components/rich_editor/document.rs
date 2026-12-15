//! The rich editor's document: a list of blocks, each with its kind and its text, and how it
//! reads and writes markdown. Text is written as typed, never escaped: what the user sees is
//! what is sent.

/// What a block is. Quotes and list items hold one line of text each; neighbors of the same
/// kind read as one quote or one list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Paragraph,
    /// Level 1 to 3.
    Heading(u8),
    Quote,
    Bullet,
    Ordered,
    /// A fenced block; its language as written after the fence, empty for none.
    Code(String),
    Rule,
}

impl BlockKind {
    /// Whether a block of this kind holds text the user types.
    pub fn has_text(&self) -> bool {
        *self != Self::Rule
    }

    fn joins(&self, next: &Self) -> bool {
        matches!(
            (self, next),
            (Self::Paragraph, Self::Paragraph)
                | (Self::Quote, Self::Quote)
                | (Self::Bullet, Self::Bullet)
                | (Self::Ordered, Self::Ordered)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockData {
    pub kind: BlockKind,
    pub text: String,
}

/// A chip as it sits in a block: where, and what it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChipData {
    /// Byte range in the block's text.
    pub range: std::ops::Range<usize>,
    pub id: String,
    /// What the text holds for it.
    pub text: String,
    /// What the chip shows.
    pub label: String,
}

/// A block with its chips, to show it again as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSnapshot {
    pub kind: BlockKind,
    pub text: String,
    pub chips: Vec<ChipData>,
}

impl BlockData {
    pub fn new(kind: BlockKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }

    pub fn paragraph(text: impl Into<String>) -> Self {
        Self::new(BlockKind::Paragraph, text)
    }
}

/// The blocks as the markdown the agent reads.
pub fn to_markdown(blocks: &[BlockData]) -> String {
    to_markdown_raw(blocks).trim().to_owned()
}

/// The blocks as markdown without trimming leading or trailing spaces, for copying a slice.
pub(super) fn to_markdown_raw(blocks: &[BlockData]) -> String {
    let mut out = String::new();
    let mut number = 0;
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            let previous = &blocks[index - 1];
            out.push_str(if previous.kind.joins(&block.kind) {
                "\n"
            } else {
                "\n\n"
            });
            if previous.kind != BlockKind::Ordered {
                number = 0;
            }
        }
        match &block.kind {
            BlockKind::Paragraph => out.push_str(&block.text),
            BlockKind::Heading(level) => {
                out.push_str(&"#".repeat(usize::from(*level)));
                out.push(' ');
                out.push_str(&block.text);
            }
            BlockKind::Quote => {
                if block.text.is_empty() {
                    out.push('>');
                } else {
                    out.push_str("> ");
                    out.push_str(&block.text);
                }
            }
            BlockKind::Bullet => {
                out.push_str("- ");
                out.push_str(&block.text);
            }
            BlockKind::Ordered => {
                number += 1;
                out.push_str(&format!("{number}. "));
                out.push_str(&block.text);
            }
            BlockKind::Code(language) => {
                let body = if block.text.contains('\r') {
                    std::borrow::Cow::Owned(block.text.replace("\r\n", "\n").replace('\r', "\n"))
                } else {
                    std::borrow::Cow::Borrowed(block.text.as_str())
                };
                let fence = fence_delimiter(&body);
                out.push_str(&fence);
                out.push_str(language);
                out.push('\n');
                out.push_str(&body);
                out.push('\n');
                out.push_str(&fence);
            }
            BlockKind::Rule => out.push_str("---"),
        }
    }
    out
}

fn fence_delimiter(body: &str) -> String {
    let longest = body
        .split(['\n', '\r'])
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
            (ticks >= 3).then_some(ticks)
        })
        .max()
        .unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

fn opening_fence(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim();
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let rest = &trimmed[ticks..];
    rest.chars()
        .all(|char| char.is_alphanumeric() || "_+#.-".contains(char))
        .then(|| (ticks, rest.to_owned()))
}

fn is_closing_fence(line: &str, ticks: usize) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= ticks && trimmed.bytes().all(|b| b == b'`')
}

/// The language of an opening fence typed on its own line, like ```tsx; `None` otherwise.
pub fn fence_language(line: &str) -> Option<String> {
    opening_fence(line).map(|(_, language)| language)
}

fn ordered_marker(line: &str) -> Option<&str> {
    let digits = line.find(|char: char| !char.is_ascii_digit())?;
    (digits > 0)
        .then(|| line[digits..].strip_prefix(". "))
        .flatten()
}

/// What typing a markdown marker at the start of a paragraph turns it into: the new kind and
/// the text left after the marker. `None` when the text starts with no marker.
pub fn shortcut(text: &str) -> Option<(BlockKind, &str)> {
    if let Some(rest) = text.strip_prefix("> ") {
        return Some((BlockKind::Quote, rest));
    }
    if let Some(rest) = text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
        return Some((BlockKind::Bullet, rest));
    }
    if let Some(rest) = ordered_marker(text) {
        return Some((BlockKind::Ordered, rest));
    }
    for level in (1..=3u8).rev() {
        let marker = format!("{} ", "#".repeat(usize::from(level)));
        if let Some(rest) = text.strip_prefix(marker.as_str()) {
            return Some((BlockKind::Heading(level), rest));
        }
    }
    (text == "---").then_some((BlockKind::Rule, ""))
}

/// Markdown as blocks: the way a sent prompt comes back to be edited.
pub fn from_markdown(markdown: &str) -> Vec<BlockData> {
    parse_blocks(markdown.lines(), false)
}

pub(super) fn parse_pasted_markdown(markdown: &str) -> Vec<BlockData> {
    parse_blocks(markdown.split('\n'), true)
}

fn parse_blocks<'a>(
    lines: impl Iterator<Item = &'a str> + Clone,
    clipboard: bool,
) -> Vec<BlockData> {
    let mut blocks = Vec::new();
    let mut lines = lines.peekable();
    let is_blank = |line: &str| {
        if clipboard {
            line.is_empty()
        } else {
            line.trim().is_empty()
        }
    };
    while let Some(line) = lines.next() {
        if let Some((ticks, language)) = opening_fence(line) {
            let mut code = Vec::new();
            for inner in lines.by_ref() {
                if is_closing_fence(inner, ticks) {
                    break;
                }
                code.push(inner);
            }
            blocks.push(BlockData::new(BlockKind::Code(language), code.join("\n")));
            continue;
        }
        if is_blank(line) {
            let blank = std::iter::once(line).chain(lines.clone());
            let mut blank_lines = 1usize;
            while lines.peek().is_some_and(|next| is_blank(next)) {
                lines.next();
                blank_lines += 1;
            }
            let Some(&next) = lines.peek() else {
                if clipboard {
                    let separator = blocks
                        .last()
                        .is_some_and(|block| block.kind != BlockKind::Paragraph);
                    blocks.extend(blank.skip(usize::from(separator)).map(BlockData::paragraph));
                }
                continue;
            };
            let next_is_paragraph =
                next != ">" && shortcut(next).is_none() && fence_language(next).is_none();
            let Some(previous) = blocks.last() else {
                if clipboard {
                    let count = blank_lines - usize::from(!next_is_paragraph);
                    blocks.extend(blank.take(count).map(BlockData::paragraph));
                }
                continue;
            };
            let prev_is_paragraph = previous.kind == BlockKind::Paragraph;
            let empty_paragraphs = match (prev_is_paragraph, next_is_paragraph) {
                (true, true) => blank_lines,
                (true, false) | (false, true) => blank_lines.saturating_sub(1),
                (false, false) => blank_lines.saturating_sub(2),
            };
            for _ in 0..empty_paragraphs {
                blocks.push(BlockData::paragraph(""));
            }
            continue;
        }
        if line == ">" {
            blocks.push(BlockData::new(BlockKind::Quote, ""));
            continue;
        }
        match shortcut(line) {
            Some((kind, rest)) => blocks.push(BlockData::new(kind, rest)),
            None => blocks.push(BlockData::paragraph(line)),
        }
    }
    if blocks.is_empty() {
        blocks.push(BlockData::paragraph(""));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::{BlockData, BlockKind, fence_language, from_markdown, shortcut, to_markdown};

    fn doc() -> Vec<BlockData> {
        vec![
            BlockData::paragraph("aqui [image:1]"),
            BlockData::paragraph("second line"),
            BlockData::new(BlockKind::Quote, "sdas"),
            BlockData::new(BlockKind::Quote, "more"),
            BlockData::new(BlockKind::Code("tsx".into()), "const a = 1\nconst b = 2"),
            BlockData::new(BlockKind::Ordered, "one"),
            BlockData::new(BlockKind::Ordered, "two"),
            BlockData::new(BlockKind::Bullet, "dot"),
            BlockData::new(BlockKind::Heading(2), "Title"),
            BlockData::new(BlockKind::Rule, ""),
            BlockData::paragraph("end"),
        ]
    }

    const MARKDOWN: &str = "aqui [image:1]\nsecond line\n\n> sdas\n> more\n\n```tsx\nconst a = 1\nconst b = 2\n```\n\n1. one\n2. two\n\n- dot\n\n## Title\n\n---\n\nend";

    #[test]
    fn blocks_write_the_markdown_the_web_composer_writes() {
        assert_eq!(to_markdown(&doc()), MARKDOWN);
    }

    #[test]
    fn markdown_reads_back_as_the_same_blocks() {
        assert_eq!(from_markdown(MARKDOWN), doc());
        assert_eq!(
            from_markdown("a\n\nb"),
            vec![
                BlockData::paragraph("a"),
                BlockData::paragraph(""),
                BlockData::paragraph("b")
            ]
        );
        assert_eq!(from_markdown(""), vec![BlockData::paragraph("")]);
    }

    #[test]
    fn blank_lines_around_code_blocks_and_between_blocks_round_trip() {
        let blocks = vec![
            BlockData::paragraph("above"),
            BlockData::paragraph(""),
            BlockData::new(BlockKind::Code("tsx".into()), "const a = 1;"),
            BlockData::paragraph(""),
            BlockData::paragraph("below"),
            BlockData::paragraph(""),
            BlockData::paragraph(""),
            BlockData::paragraph("end"),
            BlockData::new(BlockKind::Code("rs".into()), "fn main() {}"),
            BlockData::paragraph(""),
            BlockData::new(BlockKind::Code("sh".into()), "echo hi"),
        ];
        let written = to_markdown(&blocks);
        assert_eq!(from_markdown(&written), blocks);
    }

    #[test]
    fn code_blocks_containing_fence_lines_round_trip_with_longer_delimiter() {
        let blocks = vec![
            BlockData::paragraph("before"),
            BlockData::new(BlockKind::Code("md".into()), "```ts\nconst x = 1;\n```"),
            BlockData::paragraph("after"),
        ];
        let written = to_markdown(&blocks);
        assert!(written.contains("````md\n```ts\nconst x = 1;\n```\n````"));
        assert_eq!(from_markdown(&written), blocks);

        // Bare `\r` splits into lines during clipboard normalization, so it must also bump the fence.
        let cr_blocks = vec![BlockData::new(
            BlockKind::Code("txt".into()),
            "before\r```\rafter",
        )];
        let cr_written = to_markdown(&cr_blocks);
        assert!(cr_written.starts_with("````txt\n"));
        let normalized = cr_written.replace("\r\n", "\n").replace('\r', "\n");
        assert_eq!(
            from_markdown(&normalized),
            vec![BlockData::new(
                BlockKind::Code("txt".into()),
                "before\n```\nafter",
            )]
        );
    }

    #[test]
    fn a_marker_at_the_start_turns_the_paragraph() {
        assert_eq!(shortcut("> hi"), Some((BlockKind::Quote, "hi")));
        assert_eq!(shortcut("- "), Some((BlockKind::Bullet, "")));
        assert_eq!(shortcut("* x"), Some((BlockKind::Bullet, "x")));
        assert_eq!(shortcut("12. x"), Some((BlockKind::Ordered, "x")));
        assert_eq!(shortcut("### x"), Some((BlockKind::Heading(3), "x")));
        assert_eq!(shortcut("---"), Some((BlockKind::Rule, "")));
        assert_eq!(shortcut("#hashtag"), None);
        assert_eq!(shortcut("3.5 apples"), None);
        assert_eq!(fence_language("```tsx"), Some("tsx".into()));
        assert_eq!(fence_language("```"), Some(String::new()));
        assert_eq!(fence_language("```a b"), None);
    }
}
