use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH};
use signal_hook::iterator::Signals;

use crate::terminal::{Pty, Terminal};

use super::Provider;

pub(super) fn signed_in() -> Result<bool> {
    let status = Command::new("agy")
        .args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| Provider::Gemini.launch_error(error))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("agy did not report authentication status ({status})"),
    }
}

pub(super) fn logout() -> Result<()> {
    let help = Command::new("agy")
        .args(["help", "login"])
        .output()
        .map_err(|error| Provider::Gemini.launch_error(error))?;
    if !help.status.success() || !String::from_utf8_lossy(&help.stdout).contains("--status") {
        bail!("Update agy to a version with agy login --status");
    }
    if !signed_in()? {
        return Ok(());
    }

    let mut signals = Signals::new([SIGINT, SIGTERM, SIGQUIT, SIGHUP, SIGWINCH])?;
    let mut terminal = Terminal::open()?;
    let mut agy = Pty::spawn(&terminal, &mut Command::new("agy")).context("Opening Antigravity")?;
    terminal.enter_raw()?;
    terminal.line("[ai] Opening Antigravity for /logout. Follow its prompts.")?;
    let mut checked = Instant::now();
    let mut sent = false;
    let mut screen = Vec::new();
    let mut bytes = [0; 8192];
    const PROMPT: &[u8] = b"? for shortcuts";

    loop {
        for signal in signals.pending() {
            if signal == SIGWINCH {
                agy.resize(&terminal)?;
            } else {
                bail!("Antigravity logout cancelled");
            }
        }
        let Some(count) = agy.read(&mut bytes)? else {
            if !signed_in()? {
                return Ok(());
            }
            let status = agy
                .exit_status()?
                .map_or_else(String::new, |status| format!(" ({status})"));
            bail!("agy did not confirm sign-out{status}");
        };
        if count > 0 {
            terminal.relay(&bytes[..count])?;
            if !sent {
                screen.extend_from_slice(&bytes[..count]);
                if screen.windows(PROMPT.len()).any(|window| window == PROMPT) {
                    // This shortcut hint is printed by the interactive input widget.
                    agy.queue_keys(b"/logout\r");
                    sent = true;
                }
                screen.drain(..screen.len().saturating_sub(PROMPT.len() - 1));
            }
        }
        let count = terminal.read(&mut bytes)?;
        if bytes[..count].contains(&0x03) {
            bail!("Antigravity logout cancelled");
        }
        agy.queue_keys(&bytes[..count]);
        agy.flush_keys()?;

        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if !signed_in()? {
                return Ok(());
            }
        }
    }
}
