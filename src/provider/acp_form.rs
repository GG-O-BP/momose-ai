use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use super::{Action, Writer};
use crate::tools::{Choice, Question, Work};

pub(super) fn request(writer: Writer, id: Value, params: &Value) -> Result<Action> {
    let fields = params["requestedSchema"]["properties"].as_object();
    let Some(fields) = fields.filter(|fields| params["mode"] == "form" && !fields.is_empty())
    else {
        writer.reply(&id, json!({"action":"decline"}))?;
        return Ok(Action::None);
    };

    let mut questions = Vec::new();
    let mut outputs = Vec::new();
    for (key, field) in fields {
        if let Some(main) = key.strip_suffix("_other")
            && fields
                .get(main)
                .is_some_and(|value| !options(value).is_empty())
        {
            continue;
        }
        let other = format!("{key}_other");
        let choices = options(field);
        let mut question = Question::new(field["title"].as_str().unwrap_or(key), choices);
        question.multiple = field["type"] == "array";
        question.allow_other = question.choices.is_empty() || fields.contains_key(&other);
        if let Some(description) = field["description"].as_str() {
            question.text.push('\n');
            question.text.push_str(description);
        }
        let codes = question
            .choices
            .iter()
            .map(|choice| choice.value.clone())
            .collect::<Vec<_>>();
        outputs.push((key.clone(), other, codes, question.multiple));
        questions.push(question);
    }
    if questions.is_empty() {
        writer.reply(&id, json!({"action":"decline"}))?;
        return Ok(Action::None);
    }
    Ok(Action::Work(Work::Ask(
        questions,
        Box::new(move |answers| {
            let mut content = Map::new();
            for ((key, other, choices, multiple), answer) in outputs.into_iter().zip(answers) {
                if !choices.is_empty() && answer.len() == 1 && !choices.contains(&answer[0]) {
                    content.insert(other, json!(answer[0]));
                } else if multiple {
                    content.insert(key, json!(answer));
                } else {
                    let answer = answer.first().context("Missing ACP form answer")?;
                    content.insert(key, json!(answer));
                }
            }
            writer.reply(&id, json!({"action":"accept","content":content}))
        }),
    )))
}

fn options(field: &Value) -> Vec<Choice> {
    let choices = field.get("items").unwrap_or(field);
    if let Some(variants) = choices["oneOf"].as_array() {
        variants
            .iter()
            .filter_map(|choice| {
                let value = choice["const"].as_str()?;
                Some(Choice {
                    label: choice["title"].as_str().unwrap_or(value).into(),
                    value: value.into(),
                    description: choice["description"].as_str().unwrap_or("").into(),
                })
            })
            .collect()
    } else {
        choices["enum"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|label| label.as_str().map(Choice::plain))
            .collect()
    }
}
