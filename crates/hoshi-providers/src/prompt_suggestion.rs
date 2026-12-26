//! What the user may well write next, as a provider predicts it once a turn completed.

/// Asks a provider without predictions of its own for one, in a turn it throws away.
pub(crate) const INSTRUCTION: &str = "Predict the human user's next message in their own words and language, under 20 words. Never mimic automatic notifications. If there's no clear follow-up, reply with nothing. Output only the message. Do not use tools.";

/// How the messages hoshi writes in the user's place open, which a prediction can imitate.
const AUTOMATIC: [&str; 5] = [
    "delegated task ",
    "update on pull request #",
    "note: hoshi restarted",
    "note: the usage limit cut",
    "note: the user's stop",
];

/// Characters a prediction may take, well over the 20 words asked for.
const LONGEST: usize = 300;

/// The prediction on one line and without list markers, which the composer would number
/// again; `None` when it isn't worth offering. A model asked to reply with nothing may still send a lone dash or ellipsis.
pub(crate) fn offerable(prediction: &str) -> Option<String> {
    let text = prediction
        .split_whitespace()
        .skip_while(|word| is_list_marker(word))
        .collect::<Vec<_>>()
        .join(" ");
    let lower = text.to_lowercase();
    let worth = text.chars().any(char::is_alphanumeric)
        && text.chars().count() <= LONGEST
        && !AUTOMATIC.iter().any(|opening| lower.starts_with(opening));
    worth.then_some(text)
}

fn is_list_marker(word: &str) -> bool {
    matches!(word, "-" | "*")
        || word.strip_suffix('.').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::offerable;

    #[test]
    fn only_what_a_user_could_write_is_offered() {
        assert_eq!(
            offerable(" Ahora agrega los tests\n").as_deref(),
            Some("Ahora agrega los tests")
        );
        assert_eq!(offerable("続けて").as_deref(), Some("続けて"));
        assert_eq!(
            offerable("Add tests\n\n  and commit").as_deref(),
            Some("Add tests and commit")
        );
        for listed in [
            "2. Add tests",
            "- Add tests",
            "* Add tests",
            "- 2. Add tests",
        ] {
            assert_eq!(offerable(listed).as_deref(), Some("Add tests"), "{listed}");
        }
        assert_eq!(offerable("2 works").as_deref(), Some("2 works"));
        assert!(offerable("Note: the total is wrong").is_some());
        assert!(offerable(&"a".repeat(300)).is_some());
        assert_eq!(offerable(&"a".repeat(301)), None);
        for nothing in [
            "",
            "  ",
            "—",
            "...",
            "Delegated task c (Audit) [completed]:\nDone",
            "Update on pull request #12 (Fix the cart), which hoshi is watching for you:",
            "Note: hoshi restarted, and this background work was cancelled before it finished.",
            "Note: the usage limit cut these subagents short before they finished.",
            "Note: the user's Stop also stopped these delegated tasks before they answered.",
        ] {
            assert_eq!(offerable(nothing), None, "{nothing:?}");
        }
    }
}
