//! The questions `agy` asks the user: a choice it sends as a permission whose call id starts
//! with `interaction_`, and its `ask_question` form, sent as an `elicitation/create`.

use hoshi_core::{Question, QuestionOption};
use serde_json::{Map, Value, json};

const INTERACTION_PREFIX: &str = "interaction_";
pub(super) const ASK_TOOL: &str = "ask_question";
const TEXT_MAX_CHARS: usize = 4_000;
const LABEL_MAX_CHARS: usize = 200;

/// Whether a permission request is a question rather than an approval.
pub(super) fn is_choice(params: &Value) -> bool {
    params["toolCall"]["toolCallId"]
        .as_str()
        .is_some_and(|id| id.starts_with(INTERACTION_PREFIX))
}

/// A question asked as a permission, and the option id each of its labels picks.
pub(super) fn choice(params: &Value) -> Option<(Question, Vec<(String, String)>)> {
    let mut picks: Vec<(String, String)> = Vec::new();
    for option in params["options"].as_array()? {
        let id = option["optionId"].as_str()?;
        if id.trim().is_empty() || picks.iter().any(|(_, known)| known == id) {
            return None;
        }
        let name = option["name"].as_str().map(str::trim).unwrap_or_default();
        let label = bounded(
            if name.is_empty() { id.trim() } else { name },
            LABEL_MAX_CHARS,
        );
        picks.push((label, id.to_owned()));
    }
    if picks.is_empty() {
        return None;
    }
    let question = Question {
        header: String::new(),
        question: bounded(
            params["toolCall"]["title"]
                .as_str()
                .unwrap_or_default()
                .trim(),
            TEXT_MAX_CHARS,
        ),
        options: picks
            .iter()
            .map(|(label, _)| QuestionOption {
                label: label.clone(),
                description: String::new(),
                preview: None,
            })
            .collect(),
        multi_select: false,
    };
    Some((question, picks))
}

/// The option id the user's answer picks: the option of that label, when only one has it,
/// else the one of that id.
pub(super) fn picked<'a>(picks: &'a [(String, String)], answer: &str) -> Option<&'a str> {
    let answer = answer.trim();
    let mut labeled = picks.iter().filter(|(label, _)| label == answer);
    match (labeled.next(), labeled.next()) {
        (Some((_, id)), None) => Some(id.as_str()),
        _ => picks
            .iter()
            .find(|(_, id)| id == answer || id.trim() == answer)
            .map(|(_, id)| id.as_str()),
    }
}

/// A form's field as the user answers it.
#[derive(Debug)]
struct Field {
    id: String,
    kind: Kind,
    /// The text field that takes an answer of the user's own.
    other: Option<String>,
    required: bool,
}

#[derive(Debug)]
enum Kind {
    /// Labels and the values they send.
    Choice(Vec<(String, String)>),
    Choices(Vec<(String, String)>),
    Text,
    Boolean,
    Number {
        integer: bool,
    },
}

/// A form the agent asks the user to fill in.
#[derive(Debug)]
pub(super) struct Form {
    fields: Vec<Field>,
}

/// The questions a form asks, one per field; `None` for a form hoshi can't ask.
pub(super) fn form(params: &Value) -> Option<(Vec<Question>, Form)> {
    if params["mode"].as_str().is_some_and(|mode| mode != "form") {
        return None;
    }
    let schema = &params["requestedSchema"];
    let properties = schema["properties"].as_object()?;
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut fields = Vec::new();
    for (id, property) in properties {
        let kind = kind_of(property)?;
        fields.push((id.as_str(), property, kind));
    }
    let is_text = |name: &str| {
        fields
            .iter()
            .any(|(candidate, _, kind)| *candidate == name && matches!(kind, Kind::Text))
            && !required.contains(&name)
    };
    let companions: Vec<(String, String)> = fields
        .iter()
        .filter(|(_, _, kind)| matches!(kind, Kind::Choice(_) | Kind::Choices(_)))
        .filter_map(|(id, _, _)| {
            [format!("{id}__other"), format!("{id}_other")]
                .into_iter()
                .find(|other| is_text(other))
                .map(|other| ((*id).to_owned(), other))
        })
        .collect();
    let companion = |id: &str| {
        companions
            .iter()
            .find(|(choice, _)| choice == id)
            .map(|(_, other)| other.clone())
    };
    let mut asked: Vec<(&str, &Value, Kind)> = fields
        .into_iter()
        .filter(|(id, _, _)| !companions.iter().any(|(_, other)| other == id))
        .collect();
    if asked.iter().all(|(id, _, _)| numbered(id).is_some()) {
        asked.sort_by_key(|(id, _, _)| numbered(id));
    }
    let message = params["message"].as_str().unwrap_or_default().trim();
    let mut questions = Vec::new();
    let mut form = Form { fields: Vec::new() };
    for (id, property, kind) in asked {
        let text = |key: &str| {
            property[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let options = match &kind {
            Kind::Choice(choices) | Kind::Choices(choices) => choices.clone(),
            Kind::Boolean => vec![
                ("true".into(), "true".into()),
                ("false".into(), "false".into()),
            ],
            Kind::Text | Kind::Number { .. } => Vec::new(),
        };
        let (header, asked_as) = match (text("title"), text("description")) {
            (Some(title), Some(description)) => (title, description),
            (Some(title), None) => ("", title),
            (None, Some(description)) => ("", description),
            (None, None) => ("", message),
        };
        questions.push(Question {
            header: bounded(header, LABEL_MAX_CHARS),
            question: bounded(asked_as, TEXT_MAX_CHARS),
            options: options
                .into_iter()
                .map(|(label, _)| QuestionOption {
                    label,
                    description: String::new(),
                    preview: None,
                })
                .collect(),
            multi_select: matches!(kind, Kind::Choices(_)),
        });
        form.fields.push(Field {
            id: id.to_owned(),
            other: companion(id),
            required: required.contains(&id),
            kind,
        });
    }
    (!questions.is_empty()).then_some((questions, form))
}

impl Form {
    pub(super) fn preserve_answer(&self, index: usize, answer: &str) -> bool {
        self.fields
            .get(index)
            .is_some_and(|field| match &field.kind {
                Kind::Text => true,
                Kind::Choice(choices) => value_of(choices, answer.trim()).is_some(),
                Kind::Choices(choices) => values_of(choices, answer.trim()).1.is_empty(),
                _ => false,
            })
    }
    /// What the form sends for the user's answers, one per question; `None` when a required
    /// one is left without an answer that fits it.
    pub(super) fn content(&self, answers: &[String]) -> Option<Value> {
        let mut content = Map::new();
        for (field, answer) in self.fields.iter().zip(
            answers
                .iter()
                .map(String::as_str)
                .chain(std::iter::repeat("")),
        ) {
            let answer = answer.trim();
            let mut own = None;
            let value = match &field.kind {
                Kind::Choice(choices) => match value_of(choices, answer) {
                    Some(value) => Some(json!(value)),
                    None => {
                        own = Some(answer);
                        None
                    }
                },
                Kind::Choices(choices) => {
                    let (picked, rest) = values_of(choices, answer);
                    if !rest.is_empty() {
                        own = Some(rest);
                    }
                    (!picked.is_empty()).then(|| json!(picked))
                }
                Kind::Text => (!answer.is_empty()).then(|| json!(answer)),
                Kind::Boolean => match answer {
                    "true" => Some(json!(true)),
                    "false" => Some(json!(false)),
                    _ => None,
                },
                Kind::Number { integer } => match answer.parse::<i64>() {
                    Ok(number) => Some(json!(number)),
                    Err(_) if *integer => None,
                    Err(_) => answer
                        .parse::<f64>()
                        .ok()
                        .filter(|number| number.is_finite())
                        .map(|number| json!(number)),
                },
            };
            let own = own
                .filter(|text| !text.is_empty())
                .zip(field.other.as_deref());
            match (value, own) {
                (Some(value), own) => {
                    content.insert(field.id.clone(), value);
                    if let Some((text, other)) = own {
                        content.insert(other.to_owned(), json!(text));
                    }
                }
                (None, Some(_)) if field.required => return None,
                (None, Some((text, other))) => {
                    content.insert(other.to_owned(), json!(text));
                }
                (None, None) if field.required => return None,
                (None, None) => {}
            }
        }
        Some(Value::Object(content))
    }
}

/// How hoshi asks a schema property; `None` for one it can't.
fn kind_of(property: &Value) -> Option<Kind> {
    match property["type"].as_str()? {
        "string" => match (&property["oneOf"], &property["enum"]) {
            (Value::Array(entries), _) => Some(Kind::Choice(titled(entries)?)),
            (_, Value::Array(entries)) => Some(Kind::Choice(plain(entries)?)),
            _ => Some(Kind::Text),
        },
        "array" => {
            let items = &property["items"];
            let choices = match (&items["anyOf"], &items["enum"]) {
                (Value::Array(entries), _) => titled(entries)?,
                (_, Value::Array(entries)) => plain(entries)?,
                _ => return None,
            };
            Some(Kind::Choices(apart(choices)?))
        }
        "boolean" => Some(Kind::Boolean),
        "integer" => Some(Kind::Number { integer: true }),
        "number" => Some(Kind::Number { integer: false }),
        _ => None,
    }
}

/// `{ const, title }` entries as labels and values.
fn titled(entries: &[Value]) -> Option<Vec<(String, String)>> {
    let choices: Option<Vec<(String, String)>> = entries
        .iter()
        .map(|entry| {
            let value = entry["const"].as_str()?;
            let label = entry["title"]
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or(value);
            Some((bounded(label, LABEL_MAX_CHARS), value.to_owned()))
        })
        .collect();
    choices.filter(|choices| distinct(choices))
}

fn plain(entries: &[Value]) -> Option<Vec<(String, String)>> {
    let choices: Option<Vec<(String, String)>> = entries
        .iter()
        .map(|entry| {
            let value = entry.as_str()?;
            Some((bounded(value.trim(), LABEL_MAX_CHARS), value.to_owned()))
        })
        .collect();
    choices.filter(|choices| distinct(choices))
}

fn distinct(choices: &[(String, String)]) -> bool {
    !choices.is_empty()
        && choices.iter().enumerate().all(|(at, (label, _))| {
            !label.is_empty() && choices[..at].iter().all(|(other, _)| other != label)
        })
}

/// A multiple choice's labels with no `", "` of their own, so that the answer that joins them
/// with it tells which were picked.
fn apart(choices: Vec<(String, String)>) -> Option<Vec<(String, String)>> {
    let choices: Vec<(String, String)> = choices
        .into_iter()
        .map(|(mut label, value)| {
            while label.contains(", ") {
                label = label.replace(", ", ",");
            }
            (label, value)
        })
        .collect();
    distinct(&choices).then_some(choices)
}

fn value_of<'a>(choices: &'a [(String, String)], answer: &str) -> Option<&'a str> {
    choices
        .iter()
        .find(|(label, _)| label == answer)
        .map(|(_, value)| value.as_str())
}

/// The values of the labels an answer picks, joined as hoshi joins them, and what is left.
fn values_of<'a>(choices: &[(String, String)], answer: &'a str) -> (Vec<String>, &'a str) {
    let mut picked = Vec::new();
    let mut rest = answer;
    while !rest.is_empty() {
        let found = choices
            .iter()
            .filter(|(label, _)| {
                rest.strip_prefix(label.as_str())
                    .is_some_and(|after| after.is_empty() || after.starts_with(", "))
            })
            .max_by_key(|(label, _)| label.len());
        let Some((label, value)) = found else {
            break;
        };
        if !picked.contains(value) {
            picked.push(value.clone());
        }
        let after = &rest[label.len()..];
        rest = after.strip_prefix(", ").unwrap_or(after);
    }
    (picked, rest.trim())
}

/// `n` for a field named `q<n>`.
fn numbered(id: &str) -> Option<u32> {
    id.strip_prefix('q')?.parse().ok()
}

fn bounded(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask_question() -> Value {
        json!({
            "sessionId": "s1",
            "toolCallId": "call-1",
            "mode": "form",
            "message": "The agent has 2 questions.",
            "requestedSchema": { "type": "object", "properties": {
                "q1": { "type": "string", "title": "Which color do you prefer?", "oneOf": [
                    { "const": "1", "title": "Red" }, { "const": "2", "title": "Green" },
                ] },
                "q10_other": { "type": "string", "title": "Other" },
                "q10": { "type": "string", "title": "Anything else?", "oneOf": [
                    { "const": "1", "title": "No" },
                ] },
                "q1_other": { "type": "string", "title": "Other",
                    "description": "Optional free-form answer to: Which color do you prefer?" },
                "q2": { "type": "array", "title": "Which sizes do you want?", "items": { "anyOf": [
                    { "const": "1", "title": "Small" }, { "const": "2", "title": "Medium" },
                    { "const": "3", "title": "Large" },
                ] } },
                "q2_other": { "type": "string", "title": "Other" },
            } },
        })
    }

    #[test]
    fn ask_questions_form_is_asked_in_order_with_the_others_folded_in() {
        let (questions, form) = form(&ask_question()).unwrap();
        let asked: Vec<(&str, bool, Vec<&str>)> = questions
            .iter()
            .map(|question| {
                (
                    question.question.as_str(),
                    question.multi_select,
                    question
                        .options
                        .iter()
                        .map(|option| option.label.as_str())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            asked,
            [
                ("Which color do you prefer?", false, vec!["Red", "Green"]),
                (
                    "Which sizes do you want?",
                    true,
                    vec!["Small", "Medium", "Large"]
                ),
                ("Anything else?", false, vec!["No"]),
            ]
        );
        assert_eq!(
            form.content(&[
                "Green".into(),
                "Small, Large, and a tiny one".into(),
                "".into()
            ]),
            Some(json!({ "q1": "2", "q2": ["1", "3"], "q2_other": "and a tiny one" }))
        );
        assert_eq!(
            form.content(&["Purple".into()]),
            Some(json!({ "q1_other": "Purple" }))
        );
    }

    #[test]
    fn a_required_field_left_unanswered_sends_nothing() {
        let (_, form) = form(&json!({
            "mode": "form",
            "requestedSchema": { "type": "object", "required": ["count"], "properties": {
                "count": { "type": "integer", "title": "How many?" },
            } },
        }))
        .unwrap();
        assert_eq!(form.content(&["three".into()]), None);
        assert_eq!(form.content(&["3".into()]), Some(json!({ "count": 3 })));
    }

    #[test]
    fn an_answer_of_ones_own_leaves_a_required_choice_unanswered() {
        let (_, form) = form(&json!({
            "mode": "form",
            "requestedSchema": { "type": "object", "required": ["q1"], "properties": {
                "q1": { "type": "string", "oneOf": [{ "const": "1", "title": "Red" }] },
                "q1_other": { "type": "string" },
            } },
        }))
        .unwrap();
        assert_eq!(form.content(&["Purple".into()]), None);
        assert_eq!(form.content(&["Red".into()]), Some(json!({ "q1": "1" })));
    }

    #[test]
    fn picks_of_a_multiple_choice_never_read_as_another_label() {
        let (questions, form) = form(&json!({
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {
                "q1": { "type": "array", "items": { "anyOf": [
                    { "const": "1", "title": "A" }, { "const": "2", "title": "B" },
                    { "const": "3", "title": "A, B" },
                ] } },
            } },
        }))
        .unwrap();
        let labels: Vec<&str> = questions[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, ["A", "B", "A,B"]);
        assert_eq!(
            form.content(&["A, B".into()]),
            Some(json!({ "q1": ["1", "2"] }))
        );
        assert_eq!(form.content(&["A,B".into()]), Some(json!({ "q1": ["3"] })));
    }

    #[test]
    fn a_blank_label_is_not_asked_and_never_stalls_an_answer() {
        assert!(
            form(
                &json!({ "mode": "form", "requestedSchema": { "properties": {
                "q1": { "type": "array", "items": { "enum": ["", "A"] } },
            } } })
            )
            .is_none()
        );
        let choices = vec![
            (String::new(), "0".to_owned()),
            ("A".to_owned(), "1".to_owned()),
        ];
        assert_eq!(values_of(&choices, "A"), (vec!["1".to_owned()], ""));
    }

    #[test]
    fn a_form_with_a_field_hoshi_cant_ask_is_not_asked() {
        assert!(
            form(
                &json!({ "mode": "form", "requestedSchema": { "properties": {
                "where": { "type": "object" },
            } } })
            )
            .is_none()
        );
        assert!(form(&json!({ "mode": "url", "url": "https://example.com" })).is_none());
    }

    #[test]
    fn a_choice_asked_as_a_permission_picks_by_label() {
        let params = json!({
            "toolCall": { "toolCallId": "interaction_7", "title": "Deploy to which stage?" },
            "options": [
                { "optionId": "a", "name": "Staging", "kind": "allow_once" },
                { "optionId": "b", "name": "Production", "kind": "allow_once" },
            ],
        });
        assert!(is_choice(&params));
        let (question, picks) = choice(&params).unwrap();
        assert_eq!(question.question, "Deploy to which stage?");
        assert_eq!(question.options[1].label, "Production");
        assert_eq!(picked(&picks, "Production"), Some("b"));
        assert_eq!(picked(&picks, "Somewhere else"), None);
        assert!(!is_choice(
            &json!({ "toolCall": { "toolCallId": "call_1" } })
        ));
    }

    #[test]
    fn a_choice_answers_with_the_option_id_as_sent_and_a_unique_label_first() {
        let (_, picks) = choice(&json!({
            "toolCall": { "toolCallId": "interaction_8", "title": "Which one?" },
            "options": [
                { "optionId": " a ", "name": "Keep" },
                { "optionId": "Keep", "name": "Drop" },
                { "optionId": "c", "name": "Twice" },
                { "optionId": "d", "name": "Twice" },
            ],
        }))
        .unwrap();
        assert_eq!(picked(&picks, "Keep"), Some(" a "));
        assert_eq!(picked(&picks, "a"), Some(" a "));
        assert_eq!(picked(&picks, "Twice"), None);
        assert_eq!(picked(&picks, "d"), Some("d"));
    }

    #[test]
    fn a_field_with_a_title_and_a_description_heads_its_question_with_the_title() {
        let (questions, _) = form(&json!({
            "mode": "form",
            "requestedSchema": { "properties": {
                "color": { "type": "string", "title": "Color", "description": "Which color?" },
            } },
        }))
        .unwrap();
        assert_eq!(
            (questions[0].header.as_str(), questions[0].question.as_str()),
            ("Color", "Which color?")
        );
    }

    #[test]
    fn numbers_send_only_finite_values_and_integers_exactly() {
        let (_, form) = form(&json!({
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {
                "count": { "type": "integer" },
                "ratio": { "type": "number" },
            } },
        }))
        .unwrap();
        let sent = |count: &str, ratio: &str| form.content(&[count.into(), ratio.into()]);
        assert_eq!(sent("NaN", "inf"), Some(json!({})));
        assert_eq!(sent("1e30", "NaN"), Some(json!({})));
        assert_eq!(
            sent("9007199254740993", "0.5"),
            Some(json!({ "count": 9_007_199_254_740_993_i64, "ratio": 0.5 }))
        );
        assert_eq!(
            sent("", "9007199254740993"),
            Some(json!({ "ratio": 9_007_199_254_740_993_i64 }))
        );
    }

    #[test]
    fn a_label_that_starts_another_does_not_take_its_answer() {
        let choices = vec![
            ("Option A".to_owned(), "1".to_owned()),
            ("Option A, extended".to_owned(), "2".to_owned()),
            ("B".to_owned(), "3".to_owned()),
        ];
        assert_eq!(
            values_of(&choices, "Option A, extended, B"),
            (vec!["2".to_owned(), "3".to_owned()], "")
        );
        assert_eq!(
            values_of(&choices, "Option A, , B"),
            (vec!["1".to_owned()], ", B")
        );
    }
}
