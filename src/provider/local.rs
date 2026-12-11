use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use ureq::Agent;
use ureq::http::{HeaderValue, Uri};

use super::{Backend, Event};
use crate::config::LocalConfig;
use crate::tools::{self, GUIDANCE};

const MAX_REQUESTS: usize = 64;

pub struct Local {
    agent: Agent,
    endpoint: Uri,
    model: String,
    authorization: Option<HeaderValue>,
}

impl Local {
    pub fn new(config: LocalConfig) -> Result<Self> {
        let base_url = config.base_url.trim().trim_end_matches('/');
        let endpoint: Uri = format!("{base_url}/chat/completions")
            .parse()
            .context("Invalid local API base URL")?;
        ensure!(
            matches!(endpoint.scheme_str(), Some("http" | "https"))
                && endpoint.host().is_some()
                && endpoint.query().is_none()
                && !base_url.contains('#')
                && !endpoint
                    .authority()
                    .is_some_and(|authority| authority.as_str().contains('@')),
            "Use an HTTP or HTTPS local API base URL, such as http://127.0.0.1:8000/v1"
        );
        let authorization = config
            .api_key
            .map(|key| {
                let mut value: HeaderValue = format!("Bearer {key}")
                    .parse()
                    .context("Invalid MOMOSE_AI_LOCAL_API_KEY")?;
                value.set_sensitive(true);
                Ok::<_, anyhow::Error>(value)
            })
            .transpose()?;
        let agent = Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(300)))
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            agent,
            endpoint,
            model: config.model,
            authorization,
        })
    }

    pub fn start(self, prompt: String, cwd: &Path, events: &Sender<Event>) -> Result<Backend> {
        let events = events.clone();
        let instructions = format!(
            "{GUIDANCE}\nThe initial Bash working directory is {:?}.",
            cwd.to_string_lossy()
        );
        thread::Builder::new()
            .name("local-model".into())
            .spawn(move || {
                let result = self.run(instructions, prompt, &events);
                let _ = events.send(Event::Finished(result));
            })
            .context("Starting the local model worker")?;
        Ok(Backend::Local)
    }

    fn run(&self, instructions: String, prompt: String, events: &Sender<Event>) -> Result<String> {
        let tools = tools::definitions().map(|definition| {
            json!({"type": "function", "function": {
                "name": definition["name"],
                "description": definition["description"],
                "parameters": definition["inputSchema"],
            }})
        });
        let mut messages = vec![
            json!({"role": "system", "content": instructions}),
            json!({"role": "user", "content": prompt}),
        ];
        for _ in 0..MAX_REQUESTS {
            let response = self.complete(json!({
                "model": self.model,
                "messages": messages,
                "tools": tools,
                "tool_choice": "auto",
                "stream": false,
            }))?;
            let choice = &response["choices"][0];
            let finish = choice["finish_reason"]
                .as_str()
                .context("Missing local model finish reason")?;
            ensure!(
                matches!(finish, "stop" | "tool_calls"),
                "Local model stopped with reason {finish}"
            );
            let message = &choice["message"];
            match message.get("tool_calls") {
                Some(Value::Array(calls)) if !calls.is_empty() => {
                    let mut assistant = json!({
                        "role": "assistant", "content": message["content"], "tool_calls": calls,
                    });
                    for key in ["reasoning", "reasoning_content"] {
                        if let Some(reasoning) = message[key].as_str() {
                            assistant[key] = json!(reasoning);
                        }
                    }
                    messages.push(assistant);
                    for call in calls {
                        messages.push(run_tool(call, events)?);
                    }
                }
                None | Some(Value::Null | Value::Array(_)) if finish == "stop" => {
                    return message["content"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned)
                        .context("The local model returned no answer");
                }
                _ => bail!("Invalid tool calls in the local model response"),
            }
        }
        bail!("Local model did not complete after {MAX_REQUESTS} requests")
    }

    fn complete(&self, request: Value) -> Result<Value> {
        let mut post = self.agent.post(&self.endpoint);
        if let Some(authorization) = &self.authorization {
            post = post.header("Authorization", authorization.clone());
        }
        let mut response = post
            .send_json(request)
            .with_context(|| format!("Requesting {} at {}", self.model, self.endpoint))?;
        let status = response.status();
        let body: std::result::Result<Value, _> = response.body_mut().read_json();
        if !status.is_success() {
            let details = body.as_ref().ok().and_then(|value| {
                value["error"]["message"]
                    .as_str()
                    .or_else(|| value["message"].as_str())
            });
            match details {
                Some(message) => bail!("Local model server returned HTTP {status}: {message}"),
                None => bail!("Local model server returned HTTP {status}"),
            }
        }
        body.context("Reading the local model response")
    }
}

fn run_tool(call: &Value, events: &Sender<Event>) -> Result<Value> {
    ensure!(call["type"] == "function", "Expected a local function call");
    let id = call["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Missing local tool call ID")?;
    let function = &call["function"];
    let name = function["name"]
        .as_str()
        .context("Missing local tool name")?;
    let args = function["arguments"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(Value::is_object);
    let result = if let Some(args) = args {
        let (send, receive) = mpsc::channel();
        let work = tools::call(
            name,
            &args,
            Box::new(move |result| {
                let _ = send.send(result);
                Ok(())
            }),
        )?;
        if let Some(work) = work {
            events
                .send(Event::Work(work))
                .map_err(|_| anyhow!("Local terminal closed"))?;
        }
        match receive.recv().context("Local tool was interrupted")? {
            Ok(value) => value,
            Err(error) => json!({"error": error}),
        }
    } else {
        json!({"error": "Tool arguments must be a JSON object"})
    };
    Ok(json!({"role": "tool", "tool_call_id": id, "content": result.to_string()}))
}
