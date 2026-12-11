use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use super::{Action, Driver, Mode, Writer};
use crate::tools::{Bridge, Choice, GUIDANCE, Question, Work};

pub fn configure(command: &mut Command, bridge: &Bridge) -> Result<()> {
    let executable = std::env::current_exe()?;
    let executable = executable.to_str().context("Invalid path to ai")?;
    let config = json!({
        "mcpServers": {"momose": {"command": executable, "args": bridge.args()?}}
    });
    command
        .args([
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompts",
            "host",
            "--append-system-prompt",
            GUIDANCE,
            "--strict-mcp-config",
            "--mcp-config",
        ])
        .arg(config.to_string())
        .args([
            "--allowedTools",
            "mcp__momose__run_shell,mcp__momose__ask_user",
            "--disallowedTools",
            "Bash",
        ])
        .env("MCP_TOOL_TIMEOUT", "2147483647");
    Ok(())
}

pub struct Claude {
    writer: Writer,
    is_goal: bool,
    ready: bool,
    goal_started: bool,
    goal_failed: Option<String>,
}

impl Claude {
    pub fn start(writer: Writer, mode: Mode) -> Result<Self> {
        writer.send(json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type":"text", "text": mode.slash_input()}]},
            "parent_tool_use_id": null, "session_id": ""
        }))?;
        Ok(Self {
            writer,
            is_goal: mode.is_goal(),
            ready: false,
            goal_started: false,
            goal_failed: None,
        })
    }

    fn control(&self, message: &Value) -> Result<Action> {
        let id = message["request_id"]
            .as_str()
            .context("Missing Claude request ID")?
            .to_owned();
        let request = &message["request"];
        let writer = self.writer.clone();
        if request["subtype"] != "can_use_tool" {
            writer.send(json!({
                "type": "control_response", "response": {
                    "subtype": "error", "request_id": id, "error": "Unsupported Claude control request"
                }
            }))?;
            return Ok(Action::None);
        }
        let tool = request["tool_name"]
            .as_str()
            .context("Missing Claude tool name")?;
        let input = request["input"].clone();
        if tool == "AskUserQuestion" {
            let (questions, keys) = questions(&input["questions"])?;
            return Ok(Action::Work(Work::Ask(
                questions,
                Box::new(move |answers| {
                    let answers: Map<_, _> = keys
                        .into_iter()
                        .zip(answers)
                        .map(|(question, answer)| (question, json!(answer.join(", "))))
                        .collect();
                    let mut updated = input;
                    updated["answers"] = json!(answers);
                    respond(
                        &writer,
                        &id,
                        json!({"behavior": "allow", "updatedInput": updated}),
                    )
                }),
            )));
        }

        if tool == "Bash" {
            respond(
                &writer,
                &id,
                json!({"behavior": "deny", "message": "Use momose run_shell."}),
            )?;
            return Ok(Action::None);
        }
        let mut question = Question::new(
            request["description"].as_str().map_or_else(
                || format!("Claude requests permission to use {tool}"),
                str::to_owned,
            ),
            vec![Choice::plain("allow"), Choice::plain("deny")],
        );
        question.allow_other = false;
        Ok(Action::Work(Work::Ask(
            vec![question],
            Box::new(move |answer| {
                let result = if answer[0][0] == "allow" {
                    json!({"behavior": "allow", "updatedInput": input})
                } else {
                    json!({"behavior": "deny", "message": "User denied permission."})
                };
                respond(&writer, &id, result)
            }),
        )))
    }
}

fn respond(writer: &Writer, id: &str, response: Value) -> Result<()> {
    writer.send(json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": id, "response": response}
    }))
}

pub(super) fn questions(values: &Value) -> Result<(Vec<Question>, Vec<String>)> {
    let items = values.as_array().context("Missing questions")?;
    ensure!(!items.is_empty(), "Provider sent an empty question list");
    let mut questions = Vec::new();
    let mut keys = Vec::new();
    for item in items {
        let text = item["question"].as_str().context("Missing question text")?;
        keys.push(text.to_owned());
        let choices = item["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                let mut choice = Choice::plain(option["label"].as_str()?);
                choice.description = option["description"].as_str().unwrap_or("").into();
                Some(choice)
            })
            .collect();
        let mut question = Question::new(text, choices);
        question.multiple = item["multiSelect"] == true || item["multi_select"] == true;
        questions.push(question);
    }
    Ok((questions, keys))
}

impl Driver for Claude {
    fn message(&mut self, message: Value) -> Result<Action> {
        match message["type"].as_str() {
            Some("system") if message["subtype"] == "init" => {
                if self.is_goal {
                    ensure!(
                        message["slash_commands"]
                            .as_array()
                            .is_some_and(|commands| {
                                commands.iter().any(|command| command == "goal")
                            }),
                        "This Claude Code session does not advertise /goal"
                    );
                }
                if let Some(server) = message["mcp_servers"]
                    .as_array()
                    .and_then(|servers| servers.iter().find(|server| server["name"] == "momose"))
                    && !matches!(server["status"].as_str(), Some("connected" | "pending"))
                {
                    bail!("Claude Code could not connect the terminal MCP tools");
                }
                self.ready = true;
            }
            Some("assistant") => {
                let text: Vec<_> = message["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect();
                if !text.is_empty() {
                    self.goal_started |=
                        self.is_goal && text.iter().any(|text| text.starts_with("Goal set:"));
                    if self.is_goal
                        && text.iter().any(|text| {
                            text.starts_with("Goal failed:")
                                || text.starts_with("Goal paused")
                                || text.starts_with("Goal cleared after")
                        })
                    {
                        self.goal_failed = Some(text.join("\n"));
                    }
                    return Ok(Action::Text(format!("{}\n", text.join("\n"))));
                }
            }
            Some("control_request") => return self.control(&message),
            Some("result") => {
                if let Some(reason) = self.goal_failed.take() {
                    bail!("{reason}");
                }
                if message["subtype"] == "success" && message["is_error"] == false {
                    ensure!(
                        !self.is_goal || self.goal_started,
                        "Claude Code did not confirm that a goal started"
                    );
                    return Ok(Action::Completed);
                }
                let errors: Vec<_> = message["errors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let result = message["result"]
                    .as_str()
                    .or_else(|| errors.first().copied())
                    .or_else(|| message["subtype"].as_str())
                    .unwrap_or("Claude Code run failed");
                bail!("{result}");
            }
            _ => {}
        }
        Ok(Action::None)
    }

    fn ready(&self) -> bool {
        self.ready
    }

    fn cancel(&self) -> Result<()> {
        self.writer.send(json!({
            "type": "control_request",
            "request_id": "momose-cancel",
            "request": {"subtype": "interrupt"}
        }))
    }
}
