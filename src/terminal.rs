use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::shell_integration::{BASH_PROMPT, CWD_REPLY};

pub struct Terminal {
    tty: File,
    original: libc::termios,
    raw: bool,
    active_private_modes: BTreeSet<u16>,
    display_reset: bool,
    escape: Vec<u8>,
}

impl Terminal {
    pub fn open() -> Result<Self> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .context("A foreground Linux terminal is required")?;
        let fd = tty.as_raw_fd();
        let mut original = MaybeUninit::uninit();
        // SAFETY: fd is an open terminal and original points to writable termios storage.
        unsafe {
            ensure!(
                libc::tcgetpgrp(fd) == libc::getpgrp(),
                "Run ai in the terminal foreground"
            );
            check(libc::tcgetattr(fd, original.as_mut_ptr()))?;
            Ok(Self {
                tty,
                original: original.assume_init(),
                raw: false,
                active_private_modes: BTreeSet::new(),
                display_reset: false,
                escape: Vec::new(),
            })
        }
    }

    pub fn enter_raw(&mut self) -> Result<()> {
        let mut raw = self.original;
        // SAFETY: raw is initialized, and tty remains open until after drop.
        unsafe {
            libc::cfmakeraw(&mut raw);
            check(libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &raw))?;
        }
        self.raw = true;
        Ok(())
    }

    fn size(&self) -> io::Result<libc::winsize> {
        let mut size = MaybeUninit::uninit();
        // SAFETY: TIOCGWINSZ initializes the supplied storage on success.
        unsafe {
            check(libc::ioctl(
                self.tty.as_raw_fd(),
                libc::TIOCGWINSZ,
                size.as_mut_ptr(),
            ))?;
            Ok(size.assume_init())
        }
    }

    pub fn read(&mut self, keys: &mut [u8]) -> io::Result<usize> {
        let mut tty = libc::pollfd {
            fd: self.tty.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: tty points to one initialized pollfd, and the timeout is in milliseconds.
        let ready = unsafe { libc::poll(&mut tty, 1, 20) };
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            return Ok(0);
        }
        if check(ready)? == 0 {
            return Ok(0);
        }
        let count = self.tty.read(keys)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Terminal closed",
            ));
        }
        Ok(count)
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.tty.write_all(bytes)
    }

    pub fn relay(&mut self, bytes: &[u8]) -> io::Result<()> {
        const PRIVATE_MODE: &[u8] = b"\x1b[?";
        self.display_reset = false;
        for &byte in bytes {
            match byte {
                0x1b => {
                    self.escape.clear();
                    self.escape.push(byte);
                }
                _ if self.escape.is_empty() => {}
                _ if self.escape.len() < PRIVATE_MODE.len() => {
                    if byte == PRIVATE_MODE[self.escape.len()] {
                        self.escape.push(byte);
                    } else {
                        self.escape.clear();
                    }
                }
                b'0'..=b'9' | b';' if self.escape.len() < 64 => self.escape.push(byte),
                b'h' | b'l' => {
                    let params = &self.escape[PRIVATE_MODE.len()..];
                    let modes = std::str::from_utf8(params)
                        .unwrap_or_default()
                        .split(';')
                        .filter_map(|value| value.parse::<u16>().ok())
                        // Mouse reporting, focus events, and the alternate screen.
                        .filter(|mode| matches!(*mode, 9 | 1000..=1006 | 1015 | 1016 | 1049));
                    for mode in modes {
                        if byte == b'h' {
                            self.active_private_modes.insert(mode);
                        } else {
                            self.active_private_modes.remove(&mode);
                        }
                    }
                    self.escape.clear();
                }
                _ => self.escape.clear(),
            }
        }
        self.write(bytes)
    }

    pub fn reset_display(&mut self) -> io::Result<()> {
        self.escape.clear();
        for mode in std::mem::take(&mut self.active_private_modes) {
            write!(self.tty, "\x1b[?{mode}l")?;
        }
        self.write(b"\x1b[0m\x1b[?25h\x1b[?2004l")?;
        self.display_reset = true;
        Ok(())
    }

    pub fn in_alternate_screen(&self) -> bool {
        self.active_private_modes.contains(&1049)
    }

    pub fn text(&mut self, text: &str) -> io::Result<()> {
        let mut display = String::with_capacity(text.len());
        for ch in text.chars() {
            match ch {
                '\n' => display.push_str("\r\n"),
                '\t' => display.push('\t'),
                ch if !ch.is_control() => display.push(ch),
                _ => {}
            }
        }
        self.write(display.as_bytes())
    }

    pub fn line(&mut self, line: &str) -> io::Result<()> {
        self.write(b"\r\n")?;
        self.text(line)?;
        self.write(b"\r\n")
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.raw {
            if !self.display_reset {
                let _ = self.reset_display();
                let _ = self.write(b"\r\n");
            }
            // SAFETY: original is the termios snapshot from this still-open terminal.
            unsafe {
                libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSAFLUSH, &self.original);
            }
        }
    }
}

pub struct SessionChild {
    pub process: Child,
    session: i32,
}

impl SessionChild {
    pub fn spawn(command: &mut Command, with_tty: bool) -> io::Result<Self> {
        // SAFETY: pre_exec only performs async-signal-safe syscalls and reports errno on error.
        unsafe {
            command.pre_exec(move || {
                check(libc::setsid())?;
                if with_tty {
                    check(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0))?;
                }
                Ok(())
            });
        }
        let process = command.spawn()?;
        Ok(Self {
            session: process.id() as i32,
            process,
        })
    }

    pub fn wait_briefly(&mut self) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + Duration::from_millis(350);
        loop {
            if let Some(status) = self.process.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal_session(&self, signal: i32) {
        // SAFETY: negative PID addresses the process group created by setsid.
        unsafe { libc::kill(-self.session, signal) };
        // Bash gives each job its own group within the same Linux session.
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<i32>().ok())
                else {
                    continue;
                };
                let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                let Some((_, fields)) = stat.rsplit_once(')') else {
                    continue;
                };
                if fields
                    .split_whitespace()
                    .nth(3)
                    .and_then(|value| value.parse().ok())
                    == Some(self.session)
                {
                    // SAFETY: pid is a positive PID from procfs.
                    unsafe { libc::kill(pid, signal) };
                }
            }
        }
    }
}

impl Drop for SessionChild {
    fn drop(&mut self) {
        self.signal_session(libc::SIGHUP);
        self.signal_session(libc::SIGKILL);
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

pub enum ShellEvent {
    Bytes(Vec<u8>),
    CommandStarted,
    Prompt(i32),
    Closed,
}

pub struct Shell {
    pty: Pty,
    marker: Vec<u8>,
    output: Vec<u8>,
}

impl Shell {
    pub fn spawn(tty: &Terminal, runtime: &Path, auto_sudo: bool) -> Result<Self> {
        let nonce = runtime
            .file_name()
            .and_then(|name| name.to_str())
            .context("Invalid runtime directory")?;
        let prefix = format!("ai-{nonce}:");
        let rc = runtime.join("bashrc");
        fs::write(
            &rc,
            format!(
                "PS1=\"${{{BASH_PROMPT}}}\"\n\
                 unset {BASH_PROMPT}\n\
                 export -n PS1\n\
                 PS0=$'\\036{prefix}run\\037'\n\
                 PROMPT_COMMAND='printf \"\\036{prefix}%s\\037\" \"$?\"'\n\
                 readonly PS0 PROMPT_COMMAND\n\
                 set +o history\n\
                 bind '\"\\e[99~\": redraw-current-line'\n\
                 bind 'set enable-bracketed-paste on'\n"
            ),
        )?;
        let prompt = std::env::var_os(BASH_PROMPT).unwrap_or_else(|| r"\u@\h:\w\$ ".into());
        let mut command = if auto_sudo {
            let mut launcher = Command::new("/proc/self/exe");
            launcher.arg("__momose_sudo_bash").arg(rc);
            launcher
        } else {
            let mut bash = Command::new("bash");
            bash.arg("--noprofile").arg("--rcfile").arg(rc).arg("-i");
            bash
        };
        let pty = Pty::spawn(
            tty,
            command
                .env("INPUTRC", "/dev/null")
                .env(BASH_PROMPT, prompt)
                .env_remove(CWD_REPLY)
                .env_remove(crate::config::LOCAL_API_KEY)
                .env_remove("PROMPT_COMMAND"),
        )
        .context("Starting the interactive Bash shell")?;
        Ok(Self {
            pty,
            marker: [b"\x1e", prefix.as_bytes()].concat(),
            output: Vec::new(),
        })
    }

    pub fn resize(&self, tty: &Terminal) -> Result<()> {
        self.pty.resize(tty)
    }

    pub fn working_directory(&self) -> io::Result<PathBuf> {
        fs::read_link(format!("/proc/{}/cwd", self.pty.child.process.id()))
    }

    pub fn exit_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.pty.exit_status()
    }

    fn foreground_job(&self) -> io::Result<Option<libc::pid_t>> {
        // SAFETY: the PTY master is open and refers to this Bash session's terminal.
        let group = check(unsafe { libc::tcgetpgrp(self.pty.master.as_raw_fd()) })?;
        Ok((group > 1 && group != self.pty.child.session).then_some(group))
    }

    pub fn interrupt_command(&self) -> io::Result<Option<libc::pid_t>> {
        let job = self.foreground_job()?;
        // Builtins run in Bash itself. Its interactive SIGINT handling returns to the prompt.
        let target = job.map_or(self.pty.child.session, |group| -group);
        signal_command(target, libc::SIGINT)?;
        Ok(job)
    }

    pub fn kill_foreground_job(&self, group: libc::pid_t) -> io::Result<()> {
        if self.foreground_job()? == Some(group) {
            signal_command(-group, libc::SIGKILL)?;
        }
        Ok(())
    }

    pub fn foreground_search(&self) -> io::Result<Option<libc::pid_t>> {
        let Some(pid) = self.foreground_job()? else {
            return Ok(None);
        };
        let Ok(command) = fs::read(format!("/proc/{pid}/cmdline")) else {
            return Ok(None);
        };
        Ok(is_search(&command).then_some(pid))
    }

    pub fn signal_foreground_search(
        &self,
        pid: libc::pid_t,
        signal: libc::c_int,
    ) -> io::Result<bool> {
        if self.foreground_search()? != Some(pid) {
            return Ok(false);
        }
        // Signal the search process alone. Readers such as head can drain the pipe and exit.
        signal_command(pid, signal)?;
        Ok(true)
    }

    pub fn queue_keys(&mut self, keys: &[u8]) {
        self.pty.queue_keys(keys);
    }

    pub fn redraw_prompt(&mut self) {
        self.queue_keys(b"\x1b[99~");
    }

    pub fn type_command(&mut self, command: &str, redraw: bool) {
        // Clear any unfinished manual input before typing the agent's command.
        self.queue_keys(b"\x01\x0b");
        if redraw {
            self.redraw_prompt();
        }
        // Readline treats pasted newlines and tabs as command text.
        let paste = command.contains(['\n', '\t']);
        if paste {
            self.queue_keys(b"\x1b[200~");
        }
        self.queue_keys(command.as_bytes());
        if paste {
            self.queue_keys(b"\x1b[201~");
        }
        self.queue_keys(b"\r");
    }

    pub fn flush_keys(&mut self) -> io::Result<()> {
        self.pty.flush_keys()
    }

    pub fn read(&mut self) -> Result<Vec<ShellEvent>> {
        let mut bytes = [0; 8192];
        match self.pty.read(&mut bytes)? {
            None => return Ok(vec![ShellEvent::Closed]),
            Some(0) => return Ok(Vec::new()),
            Some(count) => self.output.extend_from_slice(&bytes[..count]),
        }

        let mut events = Vec::new();
        while !self.output.is_empty() {
            let start = self
                .output
                .windows(self.marker.len())
                .position(|window| window == self.marker);
            let Some(start) = start else {
                let partial = (1..self.marker.len().min(self.output.len() + 1))
                    .rev()
                    .find(|&n| self.output.ends_with(&self.marker[..n]))
                    .unwrap_or_default();
                let count = self.output.len() - partial;
                if count > 0 {
                    events.push(ShellEvent::Bytes(self.output.drain(..count).collect()));
                }
                break;
            };
            if start > 0 {
                events.push(ShellEvent::Bytes(self.output.drain(..start).collect()));
            }
            let tail = &self.output[self.marker.len()..];
            if let Some(end) = tail.iter().take(4).position(|&byte| byte == 0x1f) {
                let event = match &tail[..end] {
                    b"run" => Some(ShellEvent::CommandStarted),
                    number => std::str::from_utf8(number)
                        .ok()
                        .and_then(|status| status.parse().ok())
                        .map(ShellEvent::Prompt),
                };
                if let Some(event) = event {
                    self.output.drain(..self.marker.len() + end + 1);
                    events.push(event);
                    continue;
                }
            } else if tail.len() < 4 {
                break;
            }
            events.push(ShellEvent::Bytes(self.output.drain(..1).collect()));
        }
        Ok(events)
    }
}

pub struct Pty {
    master: File,
    child: SessionChild,
    keys: VecDeque<u8>,
}

impl Pty {
    pub fn spawn(tty: &Terminal, command: &mut Command) -> io::Result<Self> {
        let (master, slave) = open_pty(&tty.original, &tty.size()?)?;
        let child = SessionChild::spawn(
            command
                .stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave)),
            true,
        )?;
        Ok(Self {
            master,
            child,
            keys: VecDeque::new(),
        })
    }

    pub fn resize(&self, tty: &Terminal) -> Result<()> {
        let size = tty.size()?;
        // SAFETY: master is an open PTY and size is initialized.
        unsafe {
            check(libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ,
                &size,
            ))?
        };
        Ok(())
    }

    pub fn queue_keys(&mut self, keys: &[u8]) {
        self.keys.extend(keys);
    }

    pub fn flush_keys(&mut self) -> io::Result<()> {
        while !self.keys.is_empty() {
            match self.master.write(self.keys.as_slices().0) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    self.keys.drain(..written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn read(&mut self, bytes: &mut [u8]) -> io::Result<Option<usize>> {
        match self.master.read(bytes) {
            Ok(0) => Ok(None),
            Ok(count) => Ok(Some(count)),
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(None),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(self.child.process.try_wait()?.is_none().then_some(0))
            }
            Err(error) => Err(error),
        }
    }

    pub fn exit_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.wait_briefly()
    }
}

fn open_pty(termios: &libc::termios, size: &libc::winsize) -> io::Result<(File, File)> {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty fills both descriptors on success. File then owns each descriptor.
    unsafe {
        check(libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            termios,
            size,
        ))?;
        let master = File::from_raw_fd(master);
        let slave = File::from_raw_fd(slave);
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        }
        let fd = master.as_raw_fd();
        let flags = check(libc::fcntl(fd, libc::F_GETFL))?;
        check(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
        Ok((master, slave))
    }
}

fn check(value: libc::c_int) -> io::Result<libc::c_int> {
    if value == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

fn signal_command(target: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: target identifies Bash, its foreground group, or the foreground search process.
    match check(unsafe { libc::kill(target, signal) }) {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(error) => Err(error),
    }
}

fn is_search(command: &[u8]) -> bool {
    let mut args = command.split(|&byte| byte == 0);
    let Some(program) = args
        .next()
        .and_then(|word| Path::new(OsStr::from_bytes(word)).file_name())
    else {
        return false;
    };
    match program.as_bytes() {
        b"find" => !args.any(|arg| {
            matches!(
                arg,
                b"-delete"
                    | b"-exec"
                    | b"-execdir"
                    | b"-ok"
                    | b"-okdir"
                    | b"-fprint"
                    | b"-fprint0"
                    | b"-fprintf"
                    | b"-fls"
            )
        }),
        b"rg" => true,
        b"grep" | b"egrep" | b"fgrep" => args.take_while(|&arg| arg != b"--").any(|arg| {
            matches!(arg, b"--recursive" | b"--dereference-recursive")
                || arg.strip_prefix(b"-").is_some_and(|flags| {
                    !flags.starts_with(b"-")
                        && flags.iter().any(|&flag| matches!(flag, b'r' | b'R'))
                })
        }),
        _ => false,
    }
}
