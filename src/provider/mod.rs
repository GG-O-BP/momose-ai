mod acp;
mod acp_form;
mod claude;
mod codex;
mod gemini_auth;
mod local;

use std::fmt;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::{Arc, Mutex, mpsc::Sender};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::shell_integration::{BASH_PROMPT, CWD_REPLY};
use crate::terminal::SessionChild;
use crate::tools::{Bridge, Work, write_json};

pub use local::Local;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Gpt,
    Claude,
    Gemini,
    Grok,
    Local,
}

impl FromStr for Provider {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "gpt" => Ok(Self::Gpt),
            "claude" => Ok(Self::Claude),
            "gemini" => Ok(Self::Gemini),
            "grok" => Ok(Self::Grok),
            "local" => Ok(Self::Local),
            _ => Err("Expected gpt, claude, gemini, grok or local"),
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Gpt => "gpt",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Local => "local",
        })
    }
}

#[derive(Clone, Copy)]
pub enum Auth {
    Login,
    Logout,
}

impl Auth {
    fn verb(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Logout => "logout",
        }
    }

    pub fn past_tense(self) -> &'static str {
        match self {
            Self::Login => "signed in",
            Self::Logout => "signed out",
        }
    }
}

pub enum Mode {
    Prompt(String),
    Goal(String),
}

impl Mode {
    pub fn is_goal(&self) -> bool {
        matches!(self, Self::Goal(_))
    }

    fn slash_input(&self) -> String {
        match self {
            Self::Prompt(text) => text.clone(),
            Self::Goal(goal) => format!("/goal {goal}"),
        }
    }
}

impl Provider {
    pub fn executable(self) -> Option<&'static str> {
        match self {
            Self::Gpt => Some("codex"),
            Self::Claude => Some("claude"),
            Self::Gemini => Some("agy"),
            Self::Grok => Some("grok"),
            Self::Local => None,
        }
    }

    fn launch_error(self, error: io::Error) -> anyhow::Error {
        let executable = self.executable().expect("CLI provider");
        if error.kind() == io::ErrorKind::NotFound {
            anyhow::anyhow!("{self}: install the official {executable} CLI and add it to PATH")
        } else {
            anyhow::anyhow!("{self}: could not start {executable}: {error}")
        }
    }

    pub fn authenticate(self, action: Auth) -> Result<()> {
        if matches!((self, action), (Self::Gemini, Auth::Logout)) {
            return gemini_auth::logout().context("gemini: logout failed");
        }
        let executable = self
            .executable()
            .context("Local sessions do not use ai auth")?;
        let mut process = Command::new(executable);
        match (self, action) {
            (Self::Claude, _) => {
                process.args(["auth", action.verb()]);
            }
            _ => {
                process.arg(action.verb());
            }
        }
        let status = process.status().map_err(|e| self.launch_error(e))?;
        ensure!(
            status.success(),
            "{self}: {} failed ({status}). Check the account or update the official {executable} CLI.",
            action.verb()
        );
        if self == Self::Gemini {
            ensure!(
                gemini_auth::signed_in()?,
                "{self}: agy did not confirm Google sign-in"
            );
            return Ok(());
        }
        if self != Self::Grok {
            let confirmation: &[&str] = match self {
                Self::Gpt => &["login", "status"],
                Self::Claude => &["auth", "status", "--json"],
                Self::Gemini | Self::Grok | Self::Local => unreachable!(),
            };
            let check = Command::new(executable)
                .args(confirmation)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| self.launch_error(e))?;
            let signed_in = match (self, check.status.code()) {
                (Self::Claude, Some(0 | 1)) => {
                    let json: Value = serde_json::from_slice(&check.stdout)
                        .with_context(|| format!("{self}: unsupported auth status response"))?;
                    json["loggedIn"].as_bool()
                }
                (_, Some(0)) => Some(true),
                (_, Some(1)) => Some(false),
                _ => None,
            };
            ensure!(
                signed_in == Some(matches!(action, Auth::Login)),
                "{self}: the official CLI did not confirm {}. Check the account or update {executable}.",
                action.verb()
            );
        }
        Ok(())
    }

    pub fn start_cli(
        self,
        mode: Mode,
        cwd: &Path,
        bridge: &Bridge,
        events: &Sender<Event>,
    ) -> Result<Backend> {
        let executable = self.executable().context("The local provider uses HTTP")?;
        let mut command = Command::new(executable);
        match self {
            Self::Gpt => {
                command.args(["app-server", "--disable", "shell_tool"]);
                if mode.is_goal() {
                    command.args(["--enable", "goals"]);
                }
            }
            Self::Claude => claude::configure(&mut command, bridge)?,
            Self::Gemini => {
                command.arg("acp");
            }
            Self::Grok => {
                command.args(["agent", "--no-leader", "stdio"]);
            }
            Self::Local => unreachable!(),
        }
        command
            .current_dir(cwd)
            .env_remove(BASH_PROMPT)
            .env_remove(CWD_REPLY);
        let connection =
            Connection::spawn(&mut command, events).map_err(|e| self.launch_error(e))?;
        let writer = connection.writer.clone();
        let driver: Box<dyn Driver> = match self {
            Self::Gpt => Box::new(codex::Codex::start(writer, cwd, mode)?),
            Self::Claude => Box::new(claude::Claude::start(writer, mode)?),
            Self::Gemini | Self::Grok => {
                Box::new(acp::Acp::start(writer, self, cwd, mode, bridge)?)
            }
            Self::Local => unreachable!(),
        };
        Ok(Backend::Cli { connection, driver })
    }
}

pub enum Event {
    Message(Value),
    Work(Work),
    Finished(Result<String>),
    Diagnostic(String),
    ReadError(io::Error),
    Closed,
}

pub enum Action {
    None,
    Text(String),
    Work(Work),
    Completed,
    Cancelled,
}

pub trait Driver {
    fn message(&mut self, message: Value) -> Result<Action>;
    fn ready(&self) -> bool;
    fn cancel(&self) -> Result<()> {
        Ok(())
    }
}

pub enum Backend {
    Cli {
        connection: Connection,
        driver: Box<dyn Driver>,
    },
    Local,
}

impl Backend {
    pub fn message(&mut self, message: Value) -> Result<Action> {
        match self {
            Self::Cli { driver, .. } => driver.message(message),
            Self::Local => bail!("Unexpected CLI message in a local session"),
        }
    }

    pub fn ready(&self) -> bool {
        match self {
            Self::Cli { driver, .. } => driver.ready(),
            Self::Local => true,
        }
    }

    pub fn exit_status(&mut self) -> io::Result<Option<ExitStatus>> {
        match self {
            Self::Cli { connection, .. } => connection.exit_status(),
            Self::Local => Ok(None),
        }
    }

    pub fn cancel(&self) -> Result<()> {
        match self {
            Self::Cli { driver, .. } => driver.cancel(),
            Self::Local => Ok(()),
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        match self {
            Self::Cli { connection, .. } => connection.finish(),
            Self::Local => Ok(()),
        }
    }
}

#[derive(Clone)]
struct Writer {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    jsonrpc: bool,
}

impl Writer {
    fn send(&self, mut message: Value) -> Result<()> {
        if self.jsonrpc {
            message["jsonrpc"] = json!("2.0");
        }
        let mut lock = self.stdin.lock().expect("provider stdin lock poisoned");
        let stdin = lock.as_mut().context("Provider input closed")?;
        write_json(stdin, &message).context("Writing to the provider session")
    }

    fn request(&self, id: u64, method: &str, params: Value) -> Result<()> {
        self.send(json!({"id": id, "method": method, "params": params}))
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send(json!({"method": method, "params": params}))
    }

    fn reply(&self, id: &Value, result: Value) -> Result<()> {
        self.send(json!({"id": id, "result": result}))
    }

    fn unsupported(&self, id: &Value, method: &str) -> Result<()> {
        self.send(json!({
            "id": id,
            "error": {"code": -32601, "message": format!("Unsupported provider request {method}")}
        }))
    }
}

pub struct Connection {
    child: SessionChild,
    writer: Writer,
}

impl Connection {
    fn spawn(command: &mut Command, events: &Sender<Event>) -> io::Result<Self> {
        let mut child = SessionChild::spawn(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
            false,
        )?;
        let stdout = child.process.stdout.take().unwrap();
        let stderr = child.process.stderr.take().unwrap();
        let writer = Writer {
            stdin: Arc::new(Mutex::new(child.process.stdin.take())),
            jsonrpc: command.get_program() == "agy" || command.get_program() == "grok",
        };

        let incoming = events.clone();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let event = match line {
                    Ok(line) if line.trim().is_empty() => continue,
                    Ok(line) => match serde_json::from_str(&line) {
                        Ok(message) => Event::Message(message),
                        Err(_) => Event::Diagnostic(line),
                    },
                    Err(error) => {
                        let _ = incoming.send(Event::ReadError(error));
                        return;
                    }
                };
                if incoming.send(event).is_err() {
                    return;
                }
            }
            let _ = incoming.send(Event::Closed);
        });
        let diagnostics = events.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if diagnostics.send(Event::Diagnostic(line)).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, writer })
    }

    pub fn exit_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.process.try_wait()
    }

    pub fn finish(&mut self) -> Result<()> {
        self.writer
            .stdin
            .lock()
            .expect("provider stdin lock poisoned")
            .take();
        if let Some(status) = self.child.wait_briefly()?
            && !status.success()
        {
            bail!("Provider process failed ({status})");
        }
        Ok(())
    }
}

fn rpc_result<'a>(method: &str, message: &'a Value) -> Result<&'a Value> {
    if let Some(error) = message.get("error") {
        let details = error["message"]
            .as_str()
            .unwrap_or("unknown provider error");
        bail!("{method}: {details}");
    }
    message
        .get("result")
        .with_context(|| format!("Missing {method} result"))
}
