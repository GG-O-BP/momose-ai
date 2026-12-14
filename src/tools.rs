use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::provider::Event;

pub const GUIDANCE: &str = concat!(
    "Start terminal tasks with the first necessary run_shell call. ",
    "Use run_shell for every shell command in the user's live Bash terminal. ",
    "Use ordinary sudo for authorized administrator tasks. Never request, store, ",
    "or supply a sudo password or change the user's ai sudo settings. ",
    "When a prompt only asks to connect over SSH or open an interactive program for the user, ",
    "run that foreground command with handoff_terminal set to true. The user takes over ",
    "immediately and returns to their original shell as soon as the program exits. ",
    "The shell is persistent, so its directory and environment carry over. ",
    "Honor the task's requested search scope. Otherwise start with names in the current project ",
    "or a relevant workspace. For a location request, run a shallow name search on its own, ",
    "such as find . -maxdepth 4 -iname '*keyword*', and review its results before running another search. ",
    "Inspect matching files or directories first. Search file contents with rg, git grep, or grep ",
    "in the relevant candidates. Widen the search as needed, including the home directory or / ",
    "when the task requires that scope. Common recursive searches have a short default time budget. ",
    "Set timeout_seconds for a different budget, or use 0 when the task needs to wait for a full scan. ",
    "An output limit such as head does not bound search time. Use partial output from a timeout ",
    "to decide if the result is already sufficient, or if another search is needed. ",
    "When the user's prompt only asks to move to a directory, locate it if needed, then ",
    "enter only the cd command with return_to_shell set to true. The Bash prompt shows ",
    "the new directory and the user resumes typing there immediately. ",
    "When you need a decision or information from the user, or are asked to ask a question ",
    "first, call ask_user with the question and any choices. Wait for the answer before ",
    "doing dependent work and then continue the same task. Use final text for answers the ",
    "user asked for or for results they still need after seeing the terminal."
);

pub struct Choice {
    pub label: String,
    pub value: String,
    pub description: String,
}

impl Choice {
    pub fn plain(label: &str) -> Self {
        Self {
            label: label.into(),
            value: label.into(),
            description: String::new(),
        }
    }
}

pub struct Question {
    pub text: String,
    pub choices: Vec<Choice>,
    pub allow_other: bool,
    pub secret: bool,
    pub multiple: bool,
}

impl Question {
    pub fn new(text: impl Into<String>, choices: Vec<Choice>) -> Self {
        Self {
            text: text.into(),
            choices,
            allow_other: true,
            secret: false,
            multiple: false,
        }
    }

    pub fn resolve(&self, text: &str) -> Option<Vec<String>> {
        if text.trim().is_empty() {
            return None;
        }
        let choice = |text: &str| {
            if let Ok(number) = text.trim().parse::<usize>() {
                return self.choices.get(number.checked_sub(1)?);
            }
            self.choices
                .iter()
                .find(|choice| choice.label == text.trim())
        };
        if self.multiple && text.contains(',') {
            return text
                .split(',')
                .map(|part| choice(part).map(|choice| choice.value.clone()))
                .collect();
        }
        if let Some(choice) = choice(text) {
            return Some(vec![choice.value.clone()]);
        }
        self.allow_other.then(|| vec![text.into()])
    }
}

pub type Reply<T> = Box<dyn FnOnce(T) -> Result<()> + Send>;
pub type Answers = Vec<Vec<String>>;
pub type ToolReply = std::result::Result<Value, String>;

pub struct ShellResult {
    pub status: i32,
    pub output: String,
    pub timed_out: bool,
}

pub struct ShellCommand {
    pub text: String,
    pub return_to_shell: bool,
    pub handoff_terminal: bool,
    pub timeout: Option<Duration>,
}

pub enum Work {
    Shell(ShellCommand, Reply<ShellResult>),
    Ask(Vec<Question>, Reply<Answers>),
}

pub fn definitions() -> [Value; 2] {
    [
        json!({
            "name": "run_shell",
            "description": "Type and run a Bash command in the live terminal. Returns output and exit status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "return_to_shell": {
                        "type": "boolean",
                        "description": "For a prompt that only asks to change directory, run only cd and set this to true to return control to the calling Bash on success."
                    },
                    "handoff_terminal": {
                        "type": "boolean",
                        "description": "For a prompt that only asks to open SSH or another interactive program for the user, set this to true. Hands input to the program at launch and returns directly to the original shell when it exits."
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Wall-clock budget for the command. Omit for the default budget on common searches, or use 0 when the task requires letting the search finish. On timeout the tool returns status 124, timed_out: true, and partial output. Omit when handing off the terminal."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "ask_user",
            "description": "Ask the user and wait for a reply in the same session. Options are optional.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string" },
                    "options": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["question"],
                "additionalProperties": false
            }
        }),
    ]
}

pub fn call(name: &str, args: &Value, reply: Reply<ToolReply>) -> Result<Option<Work>> {
    match name {
        "run_shell" => {
            if let Some(command) = args["command"].as_str()
                && !command.trim().is_empty()
                && command.len() <= 64 * 1024
                && !command
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                let timeout = match args.get("timeout_seconds") {
                    None | Some(Value::Null) => None,
                    Some(value) => {
                        let Some(seconds) = value.as_u64() else {
                            reply(Err("timeout_seconds must be a nonnegative integer".into()))?;
                            return Ok(None);
                        };
                        Some(Duration::from_secs(seconds))
                    }
                };
                return Ok(Some(Work::Shell(
                    ShellCommand {
                        text: command.into(),
                        return_to_shell: args["return_to_shell"] == true,
                        handoff_terminal: args["handoff_terminal"] == true,
                        timeout,
                    },
                    Box::new(move |result| {
                        let mut value =
                            json!({"exit_status": result.status, "output": result.output});
                        if result.timed_out {
                            value["timed_out"] = json!(true);
                        }
                        reply(Ok(value))
                    }),
                )));
            }
            reply(Err(
                "Provide a nonempty Bash command of at most 64 KiB".into()
            ))?;
        }
        "ask_user" => {
            if let Some(text) = args["question"].as_str()
                && !text.trim().is_empty()
            {
                let choices = args["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|label| label.as_str().map(Choice::plain))
                    .collect();
                return Ok(Some(Work::Ask(
                    vec![Question::new(text, choices)],
                    Box::new(move |answer| reply(Ok(json!({"answer": answer[0][0]})))),
                )));
            }
            reply(Err("Provide a nonempty question".into()))?;
        }
        _ => reply(Err(format!("Unknown tool {name}")))?,
    }
    Ok(None)
}

pub struct Bridge {
    listener: UnixListener,
    socket: PathBuf,
}

impl Bridge {
    pub fn new(runtime: &Path) -> Result<Self> {
        let socket = runtime.join("mcp.sock");
        let listener = UnixListener::bind(&socket).context("Opening the local tool bridge")?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, socket })
    }

    pub fn args(&self) -> Result<[String; 2]> {
        Ok([
            "__momose_mcp".into(),
            self.socket
                .to_str()
                .context("Invalid tool socket path")?
                .into(),
        ])
    }

    pub fn accept(&self, events: &Sender<Event>) -> Result<()> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let events = events.clone();
                    thread::spawn(move || {
                        if let Err(error) = bridge_request(stream, &events) {
                            let _ =
                                events.send(Event::Diagnostic(format!("Tool bridge: {error:#}")));
                        }
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn bridge_request(mut stream: UnixStream, events: &Sender<Event>) -> Result<()> {
    let mut frame = String::new();
    BufReader::new(&stream).read_line(&mut frame)?;
    let request: Value = serde_json::from_str(&frame)?;
    let name = request["name"].as_str().context("Missing tool name")?;
    let reply = Box::new(move |result: ToolReply| {
        let result = match result {
            Ok(value) => json!({
                "content": [{"type": "text", "text": value.to_string()}],
                "isError": false
            }),
            Err(message) => json!({
                "content": [{"type": "text", "text": message}],
                "isError": true
            }),
        };
        match write_json(&mut stream, &result) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(error.into()),
            Ok(()) => Ok(()),
        }
    });
    if let Some(work) = call(name, &request["arguments"], reply)? {
        let _ = events.send(Event::Work(work));
    }
    Ok(())
}

pub fn write_json(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub fn serve_mcp(socket: &Path) -> Result<()> {
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let Some(id) = request.get("id").cloned() else {
            continue;
        };
        let method = request["method"].as_str();
        let result = match method {
            Some("initialize") => json!({
                "protocolVersion": request["params"]["protocolVersion"].as_str()
                    .filter(|version| matches!(*version, "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"))
                    .unwrap_or("2025-11-25"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "momose", "version": env!("CARGO_PKG_VERSION")}
            }),
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools": definitions()}),
            Some("tools/call") => {
                let socket = socket.to_owned();
                thread::spawn(move || {
                    let response = match tool_result(&socket, &request["params"]) {
                        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                        Err(error) => json!({
                            "jsonrpc":"2.0", "id": id,
                            "error": {"code": -32000, "message": format!("{error:#}")}
                        }),
                    };
                    let _ = write_json(&mut io::stdout().lock(), &response);
                });
                continue;
            }
            _ => {
                write_json(
                    &mut io::stdout().lock(),
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                )?;
                continue;
            }
        };
        write_json(
            &mut io::stdout().lock(),
            &json!({"jsonrpc":"2.0","id":id,"result":result}),
        )?;
    }
    Ok(())
}

fn tool_result(socket: &Path, params: &Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket).context("Connecting to the terminal session")?;
    write_json(&mut stream, params)?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    serde_json::from_str(&response).context("Reading the terminal tool response")
}
