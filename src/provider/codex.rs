use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::path::Path;

use super::{Action, Driver, Mode, Writer, rpc_result};
use crate::tools::{self, Choice, Question, Work};

pub struct Codex {
    writer: Writer,
    cwd: String,
    mode: Mode,
    thread: Option<String>,
    turn: Option<String>,
    goal_status: Option<String>,
    ready: bool,
}

impl Codex {
    pub fn start(writer: Writer, cwd: &Path, mode: Mode) -> Result<Self> {
        writer.request(
            1,
            "initialize",
            json!({
                "clientInfo": {"name": "momose-ai", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
        )?;
        Ok(Self {
            writer,
            cwd: cwd
                .to_str()
                .context("Codex requires a UTF-8 working directory")?
                .into(),
            mode,
            thread: None,
            turn: None,
            goal_status: None,
            ready: false,
        })
    }

    fn response(&mut self, id: u64, message: &Value) -> Result<Action> {
        match id {
            1 => {
                rpc_result("initialize", message)?;
                self.writer.notify("initialized", Value::Null)?;
                let dynamic_tools = tools::definitions().map(|mut tool| {
                    tool["type"] = json!("function");
                    tool
                });
                self.writer.request(
                    2,
                    "thread/start",
                    json!({
                        "cwd": self.cwd,
                        "dynamicTools": dynamic_tools,
                        "ephemeral": !self.mode.is_goal(),
                        "developerInstructions": tools::GUIDANCE
                    }),
                )?;
            }
            2 => {
                let response = rpc_result("thread/start", message)?;
                let thread = response["thread"]["id"]
                    .as_str()
                    .context("Missing Codex thread ID")?;
                self.thread = Some(thread.into());
                match &self.mode {
                    Mode::Prompt(prompt) => self.writer.request(4, "turn/start", json!({
                        "threadId": thread,
                        "input": [{"type": "text", "text": prompt, "text_elements": []}]
                    }))?,
                    Mode::Goal(goal) => self.writer.request(3, "thread/goal/set", json!({
                        "threadId": thread, "objective": goal, "status": "active", "origin": "user"
                    }))?,
                }
            }
            3 => {
                let response =
                    rpc_result("thread/goal/set (requires Codex goal support)", message)?;
                let status = response["goal"]["status"]
                    .as_str()
                    .context("Codex did not register a goal")?;
                ensure!(
                    status == "active",
                    "Codex goal started with status {status}"
                );
                self.goal_status.get_or_insert_with(|| status.into());
                self.ready = true;
            }
            4 => {
                rpc_result("turn/start", message)?;
                self.ready = true;
            }
            _ => {}
        }
        Ok(Action::None)
    }

    fn notify(&mut self, method: &str, params: &Value) -> Result<Action> {
        if let Some(thread_id) = params["threadId"].as_str()
            && self.thread.as_deref() != Some(thread_id)
        {
            return Ok(Action::None);
        }
        match method {
            "turn/started" => {
                self.turn = params["turn"]["id"].as_str().map(str::to_owned);
                self.ready = true;
            }
            "item/agentMessage/delta" => {
                if let Some(text) = params["delta"].as_str() {
                    return Ok(Action::Text(text.into()));
                }
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                return Ok(Action::Text("\n".into()));
            }
            "turn/completed" => {
                self.turn = None;
                match params["turn"]["status"].as_str() {
                    Some("interrupted") => return Ok(Action::Cancelled),
                    Some("completed") => {
                        if !self.mode.is_goal() || self.goal_status.as_deref() == Some("complete") {
                            return Ok(Action::Completed);
                        }
                    }
                    _ => {
                        let message = params["turn"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex turn failed");
                        bail!("{message}");
                    }
                }
            }
            "thread/goal/updated" => {
                if let Some(status) = params["goal"]["status"].as_str() {
                    self.goal_status = Some(status.into());
                    match status {
                        "complete" if self.turn.is_none() => return Ok(Action::Completed),
                        "complete" | "active" => {}
                        "paused" => return Ok(Action::Cancelled),
                        _ => bail!("Codex goal stopped with status {status}"),
                    }
                }
            }
            "thread/goal/cleared" if self.mode.is_goal() => bail!("Codex goal was cleared"),
            _ => {}
        }
        Ok(Action::None)
    }

    fn reverse_request(&self, id: Value, method: &str, params: &Value) -> Result<Action> {
        let writer = self.writer.clone();
        if params["threadId"].as_str().is_some()
            && params["threadId"].as_str() != self.thread.as_deref()
        {
            writer.unsupported(&id, method)?;
            return Ok(Action::None);
        }
        match method {
            "item/tool/call" => {
                let name = params["tool"].as_str().context("Missing Codex tool name")?;
                let work = tools::call(
                    name,
                    &params["arguments"],
                    Box::new(move |result| {
                        let (success, text) = match result {
                            Ok(value) => (true, value.to_string()),
                            Err(message) => (false, message),
                        };
                        writer.reply(
                            &id,
                            json!({
                                "success": success,
                                "contentItems": [{"type": "inputText", "text": text}]
                            }),
                        )
                    }),
                )?;
                return Ok(work.map_or(Action::None, Action::Work));
            }
            "item/tool/requestUserInput" | "tool/requestUserInput" => {
                let list = params["questions"]
                    .as_array()
                    .context("Missing Codex questions")?;
                ensure!(!list.is_empty(), "Codex sent an empty question list");
                let mut questions = Vec::new();
                let mut keys = Vec::new();
                for item in list {
                    keys.push(
                        item["id"]
                            .as_str()
                            .context("Missing Codex question ID")?
                            .to_owned(),
                    );
                    let text = item["question"]
                        .as_str()
                        .context("Missing Codex question text")?;
                    let choices = item["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|choice| {
                            let mut option = Choice::plain(choice["label"].as_str()?);
                            option.description =
                                choice["description"].as_str().unwrap_or("").into();
                            Some(option)
                        })
                        .collect();
                    let mut question = Question::new(text, choices);
                    question.allow_other = question.choices.is_empty() || item["isOther"] == true;
                    question.secret = item["isSecret"] == true;
                    questions.push(question);
                }
                return Ok(Action::Work(Work::Ask(
                    questions,
                    Box::new(move |answers| {
                        let answers: Map<_, _> = keys
                            .into_iter()
                            .zip(answers)
                            .map(|(key, answer)| (key, json!({"answers": answer})))
                            .collect();
                        writer.reply(&id, json!({"answers": answers}))
                    }),
                )));
            }
            "item/commandExecution/requestApproval" => {
                writer.reply(&id, json!({"decision": "decline"}))?;
            }
            "item/fileChange/requestApproval" => {
                let reason = params["reason"]
                    .as_str()
                    .unwrap_or("Codex requests permission to change files.");
                let mut question = Question::new(
                    reason,
                    vec![Choice::plain("accept"), Choice::plain("decline")],
                );
                question.allow_other = false;
                return Ok(Action::Work(Work::Ask(
                    vec![question],
                    Box::new(move |answer| writer.reply(&id, json!({"decision": answer[0][0]}))),
                )));
            }
            _ => writer.unsupported(&id, method)?,
        }
        Ok(Action::None)
    }
}

impl Driver for Codex {
    fn message(&mut self, message: Value) -> Result<Action> {
        if let Some(method) = message["method"].as_str() {
            if let Some(id) = message.get("id") {
                self.reverse_request(id.clone(), method, &message["params"])
            } else {
                self.notify(method, &message["params"])
            }
        } else if let Some(id) = message["id"].as_u64() {
            self.response(id, &message)
        } else {
            Ok(Action::None)
        }
    }

    fn ready(&self) -> bool {
        self.ready
    }

    fn cancel(&self) -> Result<()> {
        if self.mode.is_goal()
            && let Some(thread) = &self.thread
        {
            self.writer.request(
                5,
                "thread/goal/set",
                json!({
                    "threadId": thread, "status": "paused", "origin": "user"
                }),
            )?;
        }
        if let (Some(thread), Some(turn)) = (&self.thread, &self.turn) {
            self.writer.request(
                6,
                "turn/interrupt",
                json!({"threadId": thread, "turnId": turn}),
            )?;
        }
        Ok(())
    }
}
