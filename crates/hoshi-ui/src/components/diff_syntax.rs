use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use syntect::parsing::{
    ParseState, Scope, ScopeStack, SyntaxDefinition, SyntaxReference, SyntaxSet, SyntaxSetBuilder,
};

use super::diff_view::{DiffLine, DiffLineKind};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// PowerShell, which `two_face` lacks, in a set of its own so that set is built only for
/// PowerShell. Code it embeds in other languages reads as plain text.
static POWERSHELL: LazyLock<SyntaxSet> = LazyLock::new(|| {
    let mut syntaxes = SyntaxSetBuilder::new();
    syntaxes.add_plain_text_syntax();
    let grammar = include_str!("../../assets/syntaxes/PowerShell.sublime-syntax");
    for grammar in [grammar, EMBEDDED_CSHARP] {
        if let Ok(syntax) = SyntaxDefinition::load_from_str(grammar, true, None) {
            syntaxes.add(syntax);
        }
    }
    syntaxes.build()
});

/// The C# that PowerShell's grammar switches to inside an `Add-Type` here-string, as plain text:
/// left unresolved, parsing would fail there and leave the rest of the text plain.
const EMBEDDED_CSHARP: &str = "%YAML 1.2
---
name: Embedded C#
scope: source.cs.embedded.powershell
hidden: true
contexts:
  main: []
";

/// Longer lines, such as minified code, stay plain: syntect slows down a lot on them.
const MAX_LINE_BYTES: usize = 2_000;

/// Theme highlight names for each line's text.
pub type LineSyntax = Vec<(Range<usize>, &'static str)>;

/// Fills in the syntax of the lines of `path`'s diff, from its extension or file name.
/// Each side is read in order, so a string or comment spanning lines keeps its color;
/// both sides start over at every hunk. Blocking: run it off the UI thread for long diffs.
pub fn highlight_diff(path: &str, lines: &mut [DiffLine]) {
    let Some(syntax) = syntax_for(path) else {
        return;
    };
    let mut names = HashMap::new();
    let mut old = Side::new(syntax);
    let mut new = Side::new(syntax);
    for line in lines {
        match line.kind {
            DiffLineKind::Hunk => {
                old = Side::new(syntax);
                new = Side::new(syntax);
            }
            DiffLineKind::Removed => line.syntax = old.line(&line.text, &mut names),
            DiffLineKind::Added => line.syntax = new.line(&line.text, &mut names),
            DiffLineKind::Context => {
                old.line(&line.text, &mut names);
                line.syntax = new.line(&line.text, &mut names);
            }
            DiffLineKind::Note => {}
        }
    }
}

/// The lines of a text that are in one language, an extension or a name such as `rs` or `sh`.
pub type CodePart = (Range<usize>, String);

/// How much of a text [`highlight_code`] reads; the rest stays plain.
const MAX_CODE_BYTES: usize = 64 * 1024;

/// Highlight names over `text`, each part read in its own language from its first line. Where
/// parts cover the same line, the later one names it; a part in a language not known leaves its
/// lines plain, as are lines no part covers and those past the text's first 64 KB.
/// Blocking: run it off the UI thread for long text.
pub fn highlight_code(text: &str, parts: &[CodePart]) -> Vec<(Range<usize>, &'static str)> {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        if start + line.len() > MAX_CODE_BYTES {
            break;
        }
        lines.push((start, line.strip_suffix('\r').unwrap_or(line)));
        start += line.len() + 1;
    }
    let mut owner = vec![None; lines.len()];
    for (part, (range, _)) in parts.iter().enumerate() {
        for line in owner.iter_mut().take(range.end).skip(range.start) {
            *line = Some(part);
        }
    }
    let mut sides: Vec<Option<Option<Side>>> = parts.iter().map(|_| None).collect();
    let mut names = HashMap::new();
    let mut highlights = Vec::new();
    for (&(start, text), part) in lines.iter().zip(owner) {
        let Some(part) = part else {
            continue;
        };
        let side = sides[part].get_or_insert_with(|| syntax_named(&parts[part].1).map(Side::new));
        let Some(side) = side else {
            continue;
        };
        highlights.extend(
            side.line(text, &mut names)
                .into_iter()
                .map(|(range, name)| (range.start + start..range.end + start, name)),
        );
    }
    highlights
}

/// A syntax and the set it is read with.
type Syntax = (&'static SyntaxReference, &'static SyntaxSet);

fn powershell() -> Option<Syntax> {
    let syntaxes = &*POWERSHELL;
    syntaxes
        .find_syntax_by_extension("ps1")
        .map(|syntax| (syntax, syntaxes))
}

fn is_powershell(token: &str) -> bool {
    ["ps1", "psm1", "psd1", "powershell", "pwsh"]
        .iter()
        .any(|name| token.eq_ignore_ascii_case(name))
}

fn known(syntax: Option<&'static SyntaxReference>) -> Option<Syntax> {
    syntax
        .filter(|syntax| syntax.name != "Plain Text")
        .map(|syntax| (syntax, &*SYNTAXES))
}

fn syntax_named(language: &str) -> Option<Syntax> {
    if language.is_empty() {
        None
    } else if is_powershell(language) {
        powershell()
    } else {
        known(SYNTAXES.find_syntax_by_token(language))
    }
}

fn syntax_for(path: &str) -> Option<Syntax> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    if extension.is_some_and(is_powershell) {
        return powershell();
    }
    known(
        extension
            .into_iter()
            .chain([name])
            .find_map(|token| SYNTAXES.find_syntax_by_extension(token)),
    )
}

struct Side {
    parser: ParseState,
    scopes: ScopeStack,
    syntaxes: &'static SyntaxSet,
    /// Past a line too long or failing to read, the parser's state is unknown: the side stays plain.
    lost: bool,
}

impl Side {
    fn new((syntax, syntaxes): Syntax) -> Self {
        Self {
            parser: ParseState::new(syntax),
            scopes: ScopeStack::new(),
            syntaxes,
            lost: false,
        }
    }

    fn line(&mut self, text: &str, names: &mut HashMap<Scope, Option<&'static str>>) -> LineSyntax {
        let mut spans = LineSyntax::new();
        if text.len() > MAX_LINE_BYTES {
            self.lost = true;
        }
        if self.lost {
            return spans;
        }
        let line = format!("{text}\n");
        let Ok(operations) = self.parser.parse_line(&line, self.syntaxes) else {
            self.lost = true;
            return spans;
        };
        let mut cursor = 0;
        for (index, operation) in operations {
            push(
                &mut spans,
                text,
                cursor..index.min(text.len()),
                &self.scopes,
                names,
            );
            let _ = self.scopes.apply(&operation);
            cursor = index;
        }
        push(&mut spans, text, cursor..text.len(), &self.scopes, names);
        spans
    }
}

/// What a bare `storage.type` scope names: the grammar uses it for both `int` and `let`.
const STORAGE_TYPE: &str = "storage.type";

const DECLARATIONS: [&str; 13] = [
    "class",
    "enum",
    "function",
    "impl",
    "interface",
    "module",
    "namespace",
    "struct",
    "trait",
    "type",
    "let",
    "var",
    "const",
];

fn declares(word: &str) -> bool {
    DECLARATIONS.contains(&word)
}

fn push(
    spans: &mut LineSyntax,
    text: &str,
    range: Range<usize>,
    scopes: &ScopeStack,
    names: &mut HashMap<Scope, Option<&'static str>>,
) {
    if range.start >= range.end {
        return;
    }
    let name = scopes
        .scopes
        .iter()
        .rev()
        .find_map(|scope| *names.entry(*scope).or_insert_with(|| semantic_name(*scope)));
    let name = match name {
        None => return,
        Some(STORAGE_TYPE) if declares(text.get(range.clone()).unwrap_or_default()) => "keyword",
        Some(STORAGE_TYPE) => "type",
        Some(name) => name,
    };
    match spans.last_mut() {
        Some((last, last_name)) if last.end == range.start && *last_name == name => {
            last.end = range.end;
        }
        _ => spans.push((range, name)),
    }
}

/// The theme's highlight name for a TextMate scope, as the code blocks of the transcript
/// name it, or `None` to let an enclosing scope decide.
fn semantic_name(scope: Scope) -> Option<&'static str> {
    let scope = scope.build_string();
    let is = |prefix: &str| {
        scope == prefix
            || scope
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    let name = if is("punctuation.definition.string")
        || is("punctuation.definition.comment")
        || is("invalid")
        || is("meta")
        || is("source")
        || is("text")
    {
        return None;
    } else if is("comment.block.documentation") || is("comment.line.documentation") {
        "comment.doc"
    } else if is("comment") {
        "comment"
    } else if is("constant.character.escape") {
        "string.escape"
    } else if is("string.regexp") {
        "string.regex"
    } else if is("string") {
        "string"
    } else if is("constant.numeric") {
        "number"
    } else if is("constant.language.boolean") {
        "boolean"
    } else if is("constant") || is("support.constant") || is("entity.name.constant") {
        "constant"
    } else if is("keyword.operator") {
        "operator"
    } else if is("keyword.control.import") {
        "preproc"
    } else if is("keyword") || is("storage.modifier") {
        "keyword"
    } else if is(STORAGE_TYPE) {
        if scope[STORAGE_TYPE.len()..].split('.').any(declares) {
            "keyword"
        } else {
            STORAGE_TYPE
        }
    } else if is("entity.name.function")
        || is("support.function")
        || is("variable.function")
        || is("meta.function-call")
    {
        "function"
    } else if is("entity.name.type")
        || is("entity.name.class")
        || is("entity.name.struct")
        || is("entity.name.enum")
        || is("entity.name.trait")
        || is("entity.name.interface")
        || is("entity.other.inherited-class")
        || is("support.type")
        || is("support.class")
    {
        "type"
    } else if is("entity.name.tag") {
        "tag"
    } else if is("entity.other.attribute-name") {
        "attribute"
    } else if is("entity.name.label") {
        "label"
    } else if is("entity.name.section") || is("markup.heading") {
        "title"
    } else if is("variable.language") {
        "variable.special"
    } else if is("variable.other.member")
        || is("variable.other.property")
        || is("support.variable.property")
        || is("meta.mapping.key")
    {
        "property"
    } else if is("variable") {
        "variable"
    } else if is("markup.bold") {
        "emphasis.strong"
    } else if is("markup.italic") {
        "emphasis"
    } else if is("markup.underline.link") {
        "link_uri"
    } else if is("markup.raw") {
        "text.literal"
    } else if is("markup.list") {
        "punctuation.list_marker"
    } else if is("punctuation.section") || is("punctuation.definition.block") {
        "punctuation.bracket"
    } else if is("punctuation.separator") || is("punctuation.terminator") {
        "punctuation.delimiter"
    } else if is("punctuation") {
        "punctuation"
    } else {
        return None;
    };
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::highlight_diff;
    use crate::parse_unified_diff;

    fn named<'a>(
        text: &'a str,
        syntax: &[(std::ops::Range<usize>, &'static str)],
    ) -> Vec<(&'a str, &'static str)> {
        syntax
            .iter()
            .map(|(range, name)| (&text[range.clone()], *name))
            .collect()
    }

    #[test]
    fn names_the_tokens_of_each_line_by_the_file_extension() {
        let mut lines = parse_unified_diff("@@ -1 +1 @@\n-const a = 1\n+const a = \"b\"");
        highlight_diff("web/next.config.ts", &mut lines);

        let removed = named(&lines[1].text, &lines[1].syntax);
        let added = named(&lines[2].text, &lines[2].syntax);
        assert!(removed.contains(&("const", "keyword")), "{removed:?}");
        assert!(removed.contains(&("1", "number")), "{removed:?}");
        assert!(added.contains(&("\"b\"", "string")), "{added:?}");
    }

    #[test]
    fn a_comment_opened_on_one_side_colors_the_lines_after_it_on_that_side_only() {
        let mut lines =
            parse_unified_diff("@@ -1,3 +1,2 @@\n-let x = 1;\n+/* new\n end */\n-let y = 2;");
        highlight_diff("src/main.rs", &mut lines);

        assert_eq!(
            named(&lines[3].text, &lines[3].syntax),
            [("end */", "comment")]
        );
        let removed = named(&lines[4].text, &lines[4].syntax);
        assert!(removed.contains(&("let", "keyword")), "{removed:?}");
    }

    #[test]
    fn a_side_stays_plain_after_a_line_too_long_to_read() {
        let long = format!("x */ {}", "a".repeat(super::MAX_LINE_BYTES));
        let mut lines =
            parse_unified_diff(&format!("@@ -1,3 +1,3 @@\n /* open\n {long}\n let y = 2;"));
        highlight_diff("src/main.rs", &mut lines);

        assert!(lines[2].syntax.is_empty());
        assert!(lines[3].syntax.is_empty());
    }

    #[test]
    fn a_storage_type_names_a_type_unless_it_declares() {
        let mut lines = parse_unified_diff("@@ -1 +1 @@\n-int count = 1;\n+let count = 1;");
        highlight_diff("src/count.c", &mut lines);
        let removed = named(&lines[1].text, &lines[1].syntax);
        assert!(removed.contains(&("int", "type")), "{removed:?}");

        let scope = syntect::parsing::Scope::new("storage.type.function.rust").unwrap();
        assert_eq!(super::semantic_name(scope), Some("keyword"));
    }

    fn code_names(text: &str, parts: &[super::CodePart]) -> Vec<(String, &'static str)> {
        super::highlight_code(text, parts)
            .into_iter()
            .map(|(range, name)| (text[range].to_owned(), name))
            .collect()
    }

    #[test]
    fn a_later_part_names_its_lines_in_its_own_language() {
        let text = "cat > a.rs <<'EOF'\nfn main() {}\nEOF\necho done";
        let names = code_names(text, &[(0..4, "sh".into()), (1..2, "rs".into())]);
        assert!(names.contains(&("cat".into(), "function")), "{names:?}");
        assert!(names.contains(&("fn".into(), "keyword")), "{names:?}");
        assert!(names.contains(&("echo".into(), "function")), "{names:?}");
    }

    #[test]
    fn a_part_in_an_unknown_language_stays_plain() {
        let text = "git commit -F - <<'EOF'\nfix: \"quoted\"\nEOF";
        let names = code_names(text, &[(0..3, "sh".into()), (1..2, "nolanguage".into())]);
        assert!(
            names.iter().all(|(text, _)| !text.contains("quoted")),
            "{names:?}"
        );
    }

    #[test]
    fn text_past_the_budget_and_parts_out_of_range_stay_plain() {
        let line = "let a = 1;\n";
        let text = line.repeat(super::MAX_CODE_BYTES / line.len() + 10);
        let lines = text.lines().count();
        let syntax = super::highlight_code(&text, &[(0..lines, "rs".into())]);
        assert!(syntax.first().is_some_and(|(range, _)| range.start == 0));
        let last = syntax
            .last()
            .map(|(range, _)| range.end)
            .unwrap_or_default();
        assert!(last <= super::MAX_CODE_BYTES, "{last}");

        let shell = "echo done\n".repeat(super::MAX_CODE_BYTES / 10 + 10);
        let text = format!("cat > a.rs <<'EOF'\nfn main() {{}}\nEOF\n{shell}");
        let lines = text.lines().count();
        let names = code_names(&text, &[(0..lines, "sh".into()), (1..2, "rs".into())]);
        assert!(
            names.contains(&("fn".into(), "keyword")),
            "{:?}",
            &names[..5]
        );

        let text = format!("{shell}fn main() {{}}");
        let lines = text.lines().count();
        let names = code_names(&text, &[(lines - 1..lines, "rs".into())]);
        assert!(names.is_empty(), "{names:?}");

        let names = code_names(
            "let a = 1;",
            &[
                (std::ops::Range { start: 5, end: 2 }, "rs".into()),
                (3..9, "rs".into()),
            ],
        );
        assert!(names.is_empty(), "{names:?}");
    }

    #[test]
    fn python_and_powershell_are_known() {
        let names = code_names("print('hi')", &[(0..1, "py".into())]);
        assert!(names.contains(&("'hi'".into(), "string")), "{names:?}");

        let text = "$text = @'\nline one\n'@ | Set-Content -Path notes.txt\nGet-Item notes.txt";
        let names = code_names(text, &[(0..4, "ps1".into())]);
        assert!(
            names.iter().any(|(text, _)| text.contains("line one")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|(text, _)| text == "Get-Item"),
            "{names:?}"
        );
        assert!(names.contains(&("text".into(), "variable")), "{names:?}");

        let text = "Add-Type -TypeDefinition @'
public class A {}
'@
'a' -match '^a+$'
Get-Item a";
        let names = code_names(text, &[(0..5, "ps1".into())]);
        for cmdlet in ["Add-Type", "Get-Item"] {
            assert!(names.iter().any(|(text, _)| text == cmdlet), "{names:?}");
        }

        let text =
            "function Show { 'x' }\nGet-Process |\nSelect-Object Name\n\"{0:N2}\" -f 1\nGet-Item a";
        let names = code_names(text, &[(0..5, "ps1".into())]);
        for cmdlet in ["Select-Object", "Get-Item"] {
            assert!(names.contains(&(cmdlet.into(), "function")), "{names:?}");
        }
    }

    #[test]
    fn an_unknown_file_stays_plain() {
        let mut lines = parse_unified_diff("@@ -1 +1 @@\n-a\n+b");
        highlight_diff("notes.unknownext", &mut lines);

        assert!(lines.iter().all(|line| line.syntax.is_empty()));
    }
}
