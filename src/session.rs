use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH};
use signal_hook::iterator::Signals;

use crate::config::{self, LocalOptions};
use crate::provider::{Action, Backend, Event, Local, Mode, Provider};
use crate::shell_integration::{open_reply, reply_directory};
use crate::sudo;
use crate::terminal::{Shell, ShellEvent, Terminal};
use crate::tools::{Answers, Bridge, Question, Reply, ShellCommand, ShellResult, Work};

const SWITCH: u8 = 0x1d;
const CANCEL: u8 = 0x03;
const CAPTURE_LIMIT: usize = 64 * 1024;
const COMMAND_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
const COMMAND_INTERRUPT_GRACE: Duration = Duration::from_secs(1);
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_CHECK_INTERVAL: Duration = Duration::from_millis(250);

pub fn run(provider: Provider, mode: Mode, options: LocalOptions) -> Result<u8> {
    let start = || match (provider, mode) {
        (Provider::Local, Mode::Prompt(prompt)) => {
            let local = Local::new(config::local(options)?)?;
            execute(provider, false, |cwd, _, events| {
                local.start(prompt, cwd, events)
            })
        }
        (Provider::Local, Mode::Goal(_)) => bail!("Use -p with the local provider"),
        (_, mode) => {
            ensure!(
                options.base_url.is_none() && options.model.is_none(),
                "Use --base-url and --model with the local provider"
            );
            execute(provider, mode.is_goal(), |cwd, bridge, events| {
                provider.start_cli(mode, cwd, bridge, events)
            })
        }
    };
    start().with_context(|| format!("{provider} session failed"))
}

fn execute(
    provider: Provider,
    goal: bool,
    start: impl FnOnce(&Path, &Bridge, &mpsc::Sender<Event>) -> Result<Backend>,
) -> Result<u8> {
    let cwd = std::env::current_dir()?;
    let mut cwd_reply = open_reply()?;
    let runtime = tempfile::Builder::new()
        .prefix("momose-")
        .tempdir_in("/tmp")?;
    let bridge = Bridge::new(runtime.path())?;
    let mut signals = Signals::new([SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH])?;
    let mut terminal = Terminal::open()?;
    terminal.enter_raw()?;
    let label = if goal { "goal" } else { "prompt" };
    if goal || cwd_reply.is_none() {
        terminal.line(&format!(
            "[ai] {provider} {label}  •  Ctrl+] switch input  •  Ctrl+C cancel"
        ))?;
    }
    let auto_sudo = sudo::activation()?;
    if auto_sudo.is_some() {
        terminal
            .line("[ai] 자동 sudo 활성화됨 • 관리자 명령이 별도 승인 없이 실행될 수 있습니다.")?;
    } else {
        sudo::isolate()?;
    }
    let shell = Shell::spawn(&terminal, runtime.path(), auto_sudo.is_some())?;
    let mut screen = Screen::new(&mut terminal, shell);
    if let Some(active) = auto_sudo {
        // Wait for the first Bash prompt before handing control to a provider.
        // On authentication failure no prompt, tool call or API request is sent.
        let deadline = Instant::now() + Duration::from_secs(45);
        while !screen.shell_ready {
            if let Some(status) = screen.poll_signals(&mut signals)? {
                return Ok(status);
            }
            if let Err(error) = screen.shell_events(false) {
                active.disable()?;
                return Err(error).context("Automatic sudo startup failed and was disabled");
            }
            if Instant::now() >= deadline {
                active.disable()?;
                bail!("Automatic sudo startup timed out and was disabled");
            }
            if !screen.shell_ready && !screen.read_keys()? {
                return Ok(130);
            }
        }
        sudo::isolate()?;
    }
    let (send, receive) = mpsc::channel();
    let mut backend = start(&cwd, &bridge, &send)?;
    let executable = provider.executable().unwrap_or("local model server");
    let startup_deadline = Instant::now() + Duration::from_secs(45);
    let mut completed = false;
    loop {
        if let Some(status) = screen.poll_signals(&mut signals)? {
            let _ = backend.cancel();
            let _ = backend.finish();
            screen.finish("Cancelled")?;
            return Ok(status);
        }

        bridge.accept(&send)?;
        if screen.shell_events(!goal && cwd_reply.is_some())?
            && let Some(reply) = cwd_reply.as_mut()
        {
            screen.terminal.reset_display()?;
            reply_directory(reply, &cwd, &screen.shell.working_directory()?)?;
            let _ = backend.cancel();
            let _ = backend.finish();
            return Ok(0);
        }
        screen.check_running_command()?;
        for event in receive.try_iter().take(128) {
            let action = match event {
                Event::Message(message) => backend.message(message)?,
                Event::Work(work) => Action::Work(work),
                Event::Finished(result) => {
                    screen.agent_output.push_str(&result?);
                    Action::Completed
                }
                Event::Diagnostic(line) => {
                    screen.diagnostic(&line)?;
                    continue;
                }
                Event::ReadError(error) => return Err(error).context("Reading the CLI protocol"),
                Event::Closed if completed => break,
                Event::Closed => {
                    backend.finish()?;
                    bail!(
                        "{executable} exited before completing the {label}. Check sign-in and CLI version."
                    );
                }
            };
            match action {
                Action::None => {}
                Action::Text(message) => screen.agent_output.push_str(&message),
                Action::Work(Work::Shell(command, reply))
                    if command.return_to_shell && !goal && cwd_reply.is_none() =>
                {
                    reply(ShellResult {
                        status: 1,
                        output: "Load the Bash integration in the calling shell with source <(command ai shell-init).".into(),
                        timed_out: false,
                    })?;
                }
                Action::Work(work) => screen.work(work)?,
                Action::Completed => completed = true,
                Action::Cancelled => {
                    let _ = backend.finish();
                    screen.finish("Cancelled")?;
                    return Ok(130);
                }
            }
        }
        if let Some(status) = backend.exit_status()?
            && !status.success()
        {
            bail!("{executable} failed ({status})");
        }

        if screen.schedule(!goal)? {
            let _ = backend.cancel();
            drop(backend);
            let status = screen.wait_for_terminal_program(&mut signals)?;
            if let (0, Some(reply)) = (status, &mut cwd_reply) {
                match screen.shell.working_directory() {
                    Ok(directory) => reply_directory(reply, &cwd, &directory)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            screen.terminal.reset_display()?;
            return Ok(status);
        }
        if completed && screen.is_idle() {
            backend.finish()?;
            screen.finish("Completed")?;
            if let Some(reply) = &mut cwd_reply {
                reply_directory(reply, &cwd, &screen.shell.working_directory()?)?;
            }
            return Ok(0);
        }
        if !backend.ready() && Instant::now() >= startup_deadline {
            bail!("{executable} did not start the {label}. Check sign-in and CLI version.");
        }

        if !screen.read_keys()? {
            let _ = backend.cancel();
            let _ = backend.finish();
            screen.finish("Cancelled")?;
            return Ok(130);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Agent,
    Question,
    Shell,
}

struct Screen<'a> {
    terminal: &'a mut Terminal,
    shell: Shell,
    shell_ready: bool,
    shell_busy: bool,
    prompt_dirty: bool,
    manual: bool,
    focus: Focus,
    commands: VecDeque<(ShellCommand, Reply<ShellResult>)>,
    running: Option<Running>,
    questions: VecDeque<Interaction>,
    agent_output: String,
    diagnostics: String,
}

struct Running {
    reply: Reply<ShellResult>,
    output: Vec<u8>,
    started: Option<Instant>,
    truncated: bool,
    return_to_shell: bool,
    timeout: Option<Duration>,
    search: Option<SearchWatch>,
    timed_out: bool,
    interrupt: Option<(Interrupted, Instant)>,
    next_progress: Duration,
}

#[derive(Clone, Copy)]
enum Interrupted {
    Job(libc::pid_t),
    Search(libc::pid_t),
}

#[derive(Default)]
struct SearchWatch {
    next_check: Duration,
    current: Option<SearchProcess>,
}

struct SearchProcess {
    pid: libc::pid_t,
    started: Duration,
    interrupted: bool,
}

impl SearchWatch {
    fn expired(&mut self, shell: &Shell, elapsed: Duration) -> Result<Option<libc::pid_t>> {
        if elapsed < self.next_check {
            return Ok(None);
        }
        self.next_check = elapsed + SEARCH_CHECK_INTERVAL;
        let Some(pid) = shell
            .foreground_search()
            .context("Checking the foreground search")?
        else {
            self.current = None;
            return Ok(None);
        };
        let search = match &mut self.current {
            Some(search) if search.pid == pid => search,
            current => current.insert(SearchProcess {
                pid,
                started: elapsed,
                interrupted: false,
            }),
        };
        if !search.interrupted && elapsed - search.started >= DEFAULT_SEARCH_TIMEOUT {
            search.interrupted = true;
            return Ok(Some(pid));
        }
        Ok(None)
    }
}

impl Running {
    fn capture(&mut self, bytes: &[u8]) {
        if let Some(started) = self.started {
            self.next_progress = started.elapsed() + COMMAND_PROGRESS_INTERVAL;
            let available = CAPTURE_LIMIT - self.output.len();
            self.output
                .extend_from_slice(&bytes[..available.min(bytes.len())]);
            self.truncated |= bytes.len() > available;
        }
    }

    fn complete(self, status: i32) -> Result<()> {
        let mut output = String::from_utf8_lossy(&self.output).replace("\r\n", "\n");
        if self.truncated {
            output.push_str("\n[ai] Output truncated after 64 KiB");
        }
        (self.reply)(ShellResult {
            status: if self.timed_out { 124 } else { status },
            output,
            timed_out: self.timed_out,
        })
    }
}

struct Interaction {
    questions: VecDeque<Question>,
    reply: Reply<Answers>,
    answers: Answers,
    buffer: Vec<u8>,
    escape: Escape,
}

#[derive(Default)]
enum Escape {
    #[default]
    None,
    Start,
    Sequence,
}

impl Interaction {
    fn new(questions: Vec<Question>, reply: Reply<Answers>) -> Self {
        Self {
            questions: questions.into(),
            reply,
            answers: Vec::new(),
            buffer: Vec::new(),
            escape: Escape::None,
        }
    }

    fn question(&self) -> &Question {
        self.questions.front().expect("active question")
    }

    fn write_prompt(&self, terminal: &mut Terminal) -> Result<()> {
        terminal.write(b"\r\x1b[2Kagent> ")?;
        match std::str::from_utf8(&self.buffer) {
            Ok(text) if self.question().secret => {
                terminal.write(&vec![b'*'; text.chars().count()])?
            }
            Ok(text) => terminal.text(text)?,
            Err(_) => {}
        }
        Ok(())
    }

    fn edit(&mut self, key: u8) -> bool {
        match self.escape {
            Escape::Start => {
                self.escape = if matches!(key, b'[' | b'O') {
                    Escape::Sequence
                } else {
                    Escape::None
                };
                return false;
            }
            Escape::Sequence => {
                if (0x40..=0x7e).contains(&key) {
                    self.escape = Escape::None;
                }
                return false;
            }
            Escape::None => {}
        }
        match key {
            0x1b => self.escape = Escape::Start,
            0x08 | 0x7f => {
                if let Some(pos) = self.buffer.iter().rposition(|&b| b & 0xc0 != 0x80) {
                    self.buffer.truncate(pos);
                    return true;
                }
            }
            0x15 => {
                self.buffer.clear();
                return true;
            }
            0x20..=0x7e | 0x80..=0xff if self.buffer.len() < CAPTURE_LIMIT => {
                self.buffer.push(key);
                return std::str::from_utf8(&self.buffer).is_ok();
            }
            _ => {}
        }
        false
    }
}

impl<'a> Screen<'a> {
    fn new(terminal: &'a mut Terminal, shell: Shell) -> Self {
        Self {
            terminal,
            shell,
            shell_ready: false,
            shell_busy: false,
            prompt_dirty: false,
            manual: false,
            focus: Focus::Agent,
            commands: VecDeque::new(),
            running: None,
            questions: VecDeque::new(),
            agent_output: String::new(),
            diagnostics: String::new(),
        }
    }

    fn is_idle(&self) -> bool {
        self.running.is_none()
            && self.commands.is_empty()
            && self.questions.is_empty()
            && !self.manual
            && !self.shell_busy
    }

    fn poll_signals(&mut self, signals: &mut Signals) -> Result<Option<u8>> {
        for signal in signals.pending() {
            if signal != SIGWINCH {
                return Ok(Some(128 + signal as u8));
            }
            self.shell.resize(self.terminal)?;
        }
        Ok(None)
    }

    fn wait_for_terminal_program(&mut self, signals: &mut Signals) -> Result<u8> {
        let mut keys = [0; 1024];
        loop {
            if let Some(status) = self.poll_signals(signals)? {
                return Ok(status);
            }
            for event in self.shell.read()? {
                match event {
                    ShellEvent::Bytes(bytes) => self.terminal.relay(&bytes)?,
                    ShellEvent::CommandStarted => {}
                    // Stop before relaying the PTY's next prompt. The caller owns input now.
                    ShellEvent::Prompt(status) => return Ok(u8::try_from(status)?),
                    ShellEvent::Closed => {
                        let status = self
                            .shell
                            .exit_status()?
                            .context("The foreground program closed its terminal before exiting")?;
                        return Ok(status.code().unwrap_or(1) as u8);
                    }
                }
            }
            let count = self.terminal.read(&mut keys)?;
            if keys[..count].contains(&CANCEL) {
                return Ok(130);
            }
            self.shell.queue_keys(&keys[..count]);
            self.shell.flush_keys()?;
        }
    }

    fn finish(&mut self, label: &str) -> Result<()> {
        self.terminal.reset_display()?;
        if label == "Completed" && !self.agent_output.trim().is_empty() {
            self.terminal.line(self.agent_output.trim_end())?;
        }
        self.terminal.line(&format!("[ai] {label}"))?;
        Ok(())
    }

    fn note(&mut self, line: &str) -> Result<()> {
        self.prompt_dirty = true;
        self.terminal.line(line)?;
        Ok(())
    }

    fn shell_events(&mut self, allow_return_to_shell: bool) -> Result<bool> {
        for event in self.shell.read()? {
            match event {
                ShellEvent::Bytes(bytes) => {
                    self.terminal.relay(&bytes)?;
                    if let Some(running) = &mut self.running {
                        running.capture(&bytes);
                    }
                }
                ShellEvent::CommandStarted => {
                    self.shell_busy = true;
                    if let Some(running) = &mut self.running {
                        running.started.get_or_insert_with(Instant::now);
                    }
                }
                ShellEvent::Prompt(status) => {
                    self.shell_ready = true;
                    self.shell_busy = false;
                    self.prompt_dirty = false;
                    if let Some(running) = self.running.take() {
                        let return_to_shell = allow_return_to_shell
                            && running.return_to_shell
                            && !running.timed_out
                            && status == 0
                            && self.commands.is_empty()
                            && self.questions.is_empty()
                            && !self.manual;
                        running.complete(status)?;
                        if return_to_shell {
                            return Ok(true);
                        }
                    }
                }
                ShellEvent::Closed => bail!("The interactive Bash session exited"),
            }
        }
        Ok(false)
    }

    fn check_running_command(&mut self) -> Result<()> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        let Some(started) = running.started else {
            return Ok(());
        };
        let now = Instant::now();
        let elapsed = now.duration_since(started);
        if let Some((target, deadline)) = running.interrupt
            && now >= deadline
        {
            match target {
                Interrupted::Job(group) => self.shell.kill_foreground_job(group),
                Interrupted::Search(pid) => self
                    .shell
                    .signal_foreground_search(pid, libc::SIGKILL)
                    .map(|_| ()),
            }
            .context("Stopping the timed-out command")?;
            running.interrupt = None;
        }
        let notice = if !running.timed_out
            && running
                .timeout
                .is_some_and(|timeout| !timeout.is_zero() && elapsed >= timeout)
        {
            let job = self
                .shell
                .interrupt_command()
                .context("Interrupting the timed-out command")?;
            running.interrupt =
                job.map(|group| (Interrupted::Job(group), now + COMMAND_INTERRUPT_GRACE));
            Some(format!(
                "[ai] Command timed out after {}s",
                elapsed.as_secs()
            ))
        } else if !self.manual
            && let Some(search) = &mut running.search
            && let Some(pid) = search.expired(&self.shell, elapsed)?
            && self
                .shell
                .signal_foreground_search(pid, libc::SIGINT)
                .context("Interrupting the timed-out search")?
        {
            running.interrupt = Some((Interrupted::Search(pid), now + COMMAND_INTERRUPT_GRACE));
            Some(format!(
                "[ai] Search timed out after {}s",
                DEFAULT_SEARCH_TIMEOUT.as_secs()
            ))
        } else {
            None
        };
        if let Some(notice) = notice {
            running.timed_out = true;
            running.next_progress = elapsed + COMMAND_PROGRESS_INTERVAL;
            self.note(&notice)?;
        } else if !self.manual
            && self.questions.is_empty()
            && !self.terminal.in_alternate_screen()
            && elapsed >= running.next_progress
        {
            running.next_progress = elapsed + COMMAND_PROGRESS_INTERVAL;
            self.note(&format!(
                "[ai] Command still running ({}s)",
                elapsed.as_secs()
            ))?;
        }
        Ok(())
    }

    fn work(&mut self, work: Work) -> Result<()> {
        match work {
            Work::Shell(command, reply) => self.commands.push_back((command, reply)),
            Work::Ask(questions, reply) => {
                self.agent_output.clear();
                let show = self.questions.is_empty();
                self.questions.push_back(Interaction::new(questions, reply));
                if show {
                    self.show_question()?;
                    if self.focus == Focus::Shell {
                        self.note("[ai] Input → shell (Ctrl+] for the agent question)")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn show_question(&mut self) -> Result<()> {
        if let Some(interaction) = self.questions.front() {
            let question = interaction.question();
            self.prompt_dirty = true;
            self.terminal.line(&format!("[ai] {}", question.text))?;
            for (index, choice) in question.choices.iter().enumerate() {
                let description = if choice.description.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", choice.description)
                };
                self.terminal.text(&format!(
                    "  {}. {}{}\n",
                    index + 1,
                    choice.label,
                    description
                ))?;
            }
            if question.multiple {
                self.terminal
                    .text("Enter option numbers separated by commas.\n")?;
            }
        }
        Ok(())
    }

    fn schedule(&mut self, allow_handoff: bool) -> Result<bool> {
        if !self.manual
            && !self.shell_busy
            && self.questions.is_empty()
            && !self.diagnostics.is_empty()
        {
            let diagnostics = std::mem::take(&mut self.diagnostics);
            self.note(diagnostics.trim_end())?;
        }
        if !self.manual
            && !self.shell_busy
            && self.shell_ready
            && self.questions.is_empty()
            && let Some((command, reply)) = self.commands.pop_front()
        {
            self.agent_output.clear();
            self.shell_busy = true;
            self.shell
                .type_command(&command.text, std::mem::take(&mut self.prompt_dirty));
            if allow_handoff && command.handoff_terminal && self.commands.is_empty() {
                self.shell.flush_keys()?;
                return Ok(true);
            }
            self.running = Some(Running {
                reply,
                output: Vec::new(),
                started: None,
                truncated: false,
                return_to_shell: command.return_to_shell,
                timeout: command.timeout,
                search: command.timeout.is_none().then(SearchWatch::default),
                timed_out: false,
                interrupt: None,
                next_progress: COMMAND_PROGRESS_INTERVAL,
            });
        }

        let focus = if !self.questions.is_empty() && self.focus == Focus::Question {
            Focus::Question
        } else if self.manual || self.shell_busy {
            Focus::Shell
        } else if !self.questions.is_empty() {
            Focus::Question
        } else {
            Focus::Agent
        };
        if self.questions.is_empty() && !self.manual {
            self.focus = focus;
        } else {
            self.change_focus(focus)?;
        }
        self.shell.flush_keys()?;
        Ok(false)
    }

    fn change_focus(&mut self, focus: Focus) -> Result<()> {
        if self.focus != focus {
            self.focus = focus;
            self.note(match focus {
                Focus::Agent => "[ai] Input → agent (Ctrl+] for shell)",
                Focus::Question => "[ai] Input → agent answer (Ctrl+] for shell)",
                Focus::Shell => "[ai] Input → shell (Ctrl+] to switch)",
            })?;
            if focus == Focus::Question
                && let Some(interaction) = self.questions.front()
            {
                interaction.write_prompt(self.terminal)?;
            }
            if focus == Focus::Shell {
                self.restore_shell_prompt();
            }
        }
        Ok(())
    }

    fn restore_shell_prompt(&mut self) {
        if self.shell_ready && !self.shell_busy && std::mem::take(&mut self.prompt_dirty) {
            self.shell.redraw_prompt();
        }
    }

    fn diagnostic(&mut self, line: &str) -> Result<()> {
        let line = format!("[provider] {line}");
        if self.focus == Focus::Agent && !self.shell_busy {
            return self.note(&line);
        }
        self.diagnostics.push_str(&line);
        self.diagnostics.push('\n');
        Ok(())
    }

    fn switch(&mut self) -> Result<()> {
        match (self.focus, self.questions.is_empty()) {
            (Focus::Shell, false) => {
                self.manual = false;
                self.change_focus(Focus::Question)
            }
            (Focus::Question, false) => {
                self.manual |= !self.shell_busy;
                self.change_focus(Focus::Shell)
            }
            (Focus::Shell, true) => {
                self.manual = !self.manual;
                self.note(if self.manual {
                    "[ai] Manual shell input enabled"
                } else {
                    "[ai] Shell returned to the agent"
                })?;
                if !self.manual && !self.shell_busy {
                    self.change_focus(Focus::Agent)?;
                } else if self.manual {
                    self.restore_shell_prompt();
                }
                Ok(())
            }
            _ => {
                self.manual = true;
                self.change_focus(Focus::Shell)
            }
        }
    }

    fn read_keys(&mut self) -> Result<bool> {
        let mut keys = [0; 1024];
        let count = self.terminal.read(&mut keys)?;
        let mut after_return = false;
        for &key in &keys[..count] {
            if key == CANCEL {
                return Ok(false);
            }
            if key == SWITCH {
                self.switch()?;
                continue;
            }
            match self.focus {
                Focus::Shell => {
                    self.shell.queue_keys(&[key]);
                    if matches!(key, b'\r' | b'\n') {
                        self.shell_busy = true;
                    }
                }
                Focus::Question => {
                    if key == b'\n' && after_return {
                        after_return = false;
                        continue;
                    }
                    if matches!(key, b'\r' | b'\n') {
                        after_return = true;
                        self.submit_answer()?;
                    } else {
                        after_return = false;
                        if let Some(interaction) = self.questions.front_mut()
                            && interaction.edit(key)
                        {
                            interaction.write_prompt(self.terminal)?;
                        }
                    }
                }
                Focus::Agent => {}
            }
        }
        Ok(true)
    }

    fn submit_answer(&mut self) -> Result<()> {
        let Some(interaction) = self.questions.front_mut() else {
            return Ok(());
        };
        let text = String::from_utf8_lossy(&interaction.buffer);
        let Some(answer) = interaction.question().resolve(&text) else {
            self.terminal.line("[ai] Enter a valid answer")?;
            interaction.write_prompt(self.terminal)?;
            return Ok(());
        };
        interaction.buffer.clear();
        interaction.answers.push(answer);
        interaction.questions.pop_front();
        if interaction.questions.is_empty() {
            let interaction = self.questions.pop_front().expect("active interaction");
            (interaction.reply)(interaction.answers)?;
        }

        self.terminal.write(b"\r\n")?;
        if !self.questions.is_empty() {
            self.show_question()?;
            self.questions
                .front()
                .expect("active question")
                .write_prompt(self.terminal)?;
        } else if self.manual || self.shell_busy {
            self.change_focus(Focus::Shell)?;
        } else {
            self.change_focus(Focus::Agent)?;
        }
        Ok(())
    }
}
