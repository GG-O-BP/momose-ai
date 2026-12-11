use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use super::{Action, Driver, Mode, Provider, Writer, rpc_result};
use crate::tools::{Bridge, Choice, GUIDANCE, Question, Work};

pub struct Acp {
    writer: Writer,
    provider: Provider,
    mode: Mode,
    cwd: String,
    mcp: Value,
    session: Option<String>,
    goal_available: Option<bool>,
    grok_goal_status: Option<String>,
    grok_prompt_finished: bool,
    gemini_result_visible: bool,
    ready: bool,
}

impl Acp {
    pub fn start(
        writer: Writer,
        provider: Provider,
        cwd: &Path,
        mode: Mode,
        bridge: &Bridge,
    ) -> Result<Self> {
        writer.request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "momose-ai", "version": env!("CARGO_PKG_VERSION")},
                "clientCapabilities": {"elicitation": {"form": {}}}
            }),
        )?;
        let executable = std::env::current_exe()?;
        let executable = executable.to_str().context("Invalid path to ai")?;
        Ok(Self {
            writer,
            provider,
            mode,
            cwd: cwd
                .to_str()
                .context("ACP requires a UTF-8 working directory")?
                .into(),
            mcp: json!({
                "name": "momose", "command": executable, "args": bridge.args()?, "env": []
            }),
            session: None,
            goal_available: None,
            grok_goal_status: None,
            grok_prompt_finished: false,
            gemini_result_visible: false,
            ready: false,
        })
    }

    fn start_prompt(&mut self) -> Result<()> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if self.ready {
            return Ok(());
        }
        if self.mode.is_goal() {
            match self.goal_available {
                Some(true) => {}
                Some(false) => bail!("This CLI session does not advertise /goal"),
                None => return Ok(()),
            }
        }
        self.writer.request(
            3,
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type":"text", "text": self.mode.slash_input()}]
            }),
        )?;
        self.ready = true;
        Ok(())
    }

    fn response(&mut self, id: u64, message: &Value) -> Result<Action> {
        match id {
            1 => {
                let result = rpc_result("ACP initialize", message)?;
                ensure!(
                    result["protocolVersion"] == 1,
                    "The CLI does not support ACP protocol version 1"
                );
                let meta = match self.provider {
                    Provider::Gemini => {
                        json!({"antigravity": {"systemPrompt": {"append": GUIDANCE}}})
                    }
                    Provider::Grok => json!({
                        "rules": GUIDANCE,
                        "mcpConfig": {"momose": {"toolTimeoutMs": 2147483647u64}},
                        "agentProfile": {
                            "name": "momose", "description": "Live terminal session",
                            "disallowed_tools": ["Bash"]
                        }
                    }),
                    _ => unreachable!(),
                };
                self.writer.request(
                    2,
                    "session/new",
                    json!({
                        "cwd": self.cwd, "mcpServers": [self.mcp], "_meta": meta
                    }),
                )?;
            }
            2 => {
                let result = rpc_result("ACP session/new", message)?;
                self.session = Some(
                    result["sessionId"]
                        .as_str()
                        .context("Missing ACP session ID")?
                        .into(),
                );
                self.start_prompt()?;
            }
            3 => {
                let result = rpc_result("ACP session/prompt", message)?;
                match result["stopReason"].as_str() {
                    Some("end_turn") => {
                        if self.provider == Provider::Grok && self.mode.is_goal() {
                            self.grok_prompt_finished = true;
                            return self.grok_goal_action();
                        }
                        if self.provider == Provider::Gemini && !self.gemini_result_visible {
                            bail!(
                                "Antigravity ended the turn without a response or a terminal tool result"
                            );
                        }
                        return Ok(Action::Completed);
                    }
                    Some("cancelled") => return Ok(Action::Cancelled),
                    Some(reason) => bail!("ACP stopped with reason {reason}"),
                    None => bail!("The CLI returned no ACP stop reason"),
                }
            }
            _ => {}
        }
        Ok(Action::None)
    }

    fn update(&mut self, params: &Value) -> Result<Action> {
        if let Some(session) = &self.session
            && params["sessionId"] != session.as_str()
        {
            return Ok(Action::None);
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("available_commands_update") if !self.ready => {
                self.goal_available = update["availableCommands"]
                    .as_array()
                    .map(|commands| commands.iter().any(|command| command["name"] == "goal"));
                self.start_prompt()?;
            }
            Some("goal_updated") if self.mode.is_goal() => {
                self.grok_goal_status = update["status"].as_str().map(str::to_owned);
                if self.grok_prompt_finished {
                    return self.grok_goal_action();
                }
            }
            Some("tool_call_update")
                if update["status"] == "completed" && is_momose_tool(update) =>
            {
                self.gemini_result_visible = true;
            }
            Some("agent_message_chunk") => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.gemini_result_visible |= !text.trim().is_empty();
                    return Ok(Action::Text(text.into()));
                }
            }
            _ => {}
        }
        Ok(Action::None)
    }

    fn grok_goal_action(&self) -> Result<Action> {
        match self.grok_goal_status.as_deref() {
            Some("completed" | "complete") => Ok(Action::Completed),
            Some("active") => Ok(Action::None),
            Some(status) => bail!("Grok goal stopped with status {status}"),
            None => bail!("Grok did not confirm that a goal started"),
        }
    }

    fn request(&self, id: Value, method: &str, params: &Value) -> Result<Action> {
        let writer = self.writer.clone();
        if params["sessionId"].as_str().is_some()
            && params["sessionId"].as_str() != self.session.as_deref()
        {
            writer.unsupported(&id, method)?;
            return Ok(Action::None);
        }
        match method {
            "session/request_permission" => {
                let tool = &params["toolCall"];
                let title = tool["title"]
                    .as_str()
                    .unwrap_or("The agent requests permission");
                let options = params["options"]
                    .as_array()
                    .context("Missing ACP permission options")?;
                let select = |kind| options.iter().find(|option| option["kind"] == kind);
                let known_tool = is_momose_tool(tool);
                let native_shell = matches!(
                    tool["name"].as_str(),
                    Some("run_command" | "send_command_input" | "Bash")
                );
                let automatic = if known_tool {
                    select("allow_once")
                } else if native_shell {
                    select("reject_once")
                } else {
                    None
                };
                if let Some(option) = automatic {
                    writer.reply(&id, selection(&option["optionId"]))?;
                    return Ok(Action::None);
                }
                if native_shell {
                    writer.reply(&id, json!({"outcome": {"outcome": "cancelled"}}))?;
                    return Ok(Action::None);
                }
                let choices: Vec<_> = options
                    .iter()
                    .filter_map(|option| {
                        Some(Choice {
                            label: option["name"].as_str()?.into(),
                            value: option["optionId"].as_str()?.into(),
                            description: String::new(),
                        })
                    })
                    .collect();
                ensure!(
                    !choices.is_empty(),
                    "The CLI sent no usable ACP permission options"
                );
                let mut question = Question::new(title, choices);
                question.allow_other = false;
                return Ok(Action::Work(Work::Ask(
                    vec![question],
                    Box::new(move |answer| writer.reply(&id, selection(&json!(answer[0][0])))),
                )));
            }
            "elicitation/create" => return super::acp_form::request(writer, id, params),
            "x.ai/ask_user_question" => {
                let (questions, keys) = super::claude::questions(&params["questions"])?;
                let labels: Vec<Vec<String>> = questions
                    .iter()
                    .map(|q| q.choices.iter().map(|c| c.label.clone()).collect())
                    .collect();
                return Ok(Action::Work(Work::Ask(
                    questions,
                    Box::new(move |answers| {
                        let mut annotations = Map::new();
                        let answers: Map<_, _> = keys
                            .into_iter()
                            .zip(answers)
                            .zip(labels)
                            .map(|((key, answer), labels)| {
                                if answer.len() == 1 && !labels.contains(&answer[0]) {
                                    annotations.insert(key.clone(), json!({"notes": answer[0]}));
                                    (key, json!(["Other"]))
                                } else {
                                    (key, json!(answer))
                                }
                            })
                            .collect();
                        writer.reply(&id, json!({"outcome": "accepted", "answers": answers, "annotations": annotations}))
                    }),
                )));
            }
            _ => writer.unsupported(&id, method)?,
        }
        Ok(Action::None)
    }
}

impl Driver for Acp {
    fn message(&mut self, message: Value) -> Result<Action> {
        if let Some(method) = message["method"].as_str() {
            let method = method.strip_prefix('_').unwrap_or(method);
            if let Some(id) = message.get("id") {
                self.request(id.clone(), method, &message["params"])
            } else if matches!(method, "session/update" | "x.ai/session/update") {
                self.update(&message["params"])
            } else {
                Ok(Action::None)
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
        if let Some(session) = &self.session {
            self.writer
                .notify("session/cancel", json!({"sessionId": session}))?;
        }
        Ok(())
    }
}

fn selection(option: &Value) -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": option}})
}

fn is_momose_tool(tool: &Value) -> bool {
    let input = &tool["rawInput"];
    (input["ServerName"] == "momose"
        && matches!(input["ToolName"].as_str(), Some("run_shell" | "ask_user")))
        || matches!(
            tool["name"].as_str(),
            Some("momose__run_shell" | "momose__ask_user")
        )
}
