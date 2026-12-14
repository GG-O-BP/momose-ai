use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use bpaf::{Parser, construct, pure};
use linux_keyutils::{
    Key, KeyError, KeyPermissionsBuilder, KeyRing, KeyRingIdentifier, Permission,
};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;
use zeroize::Zeroizing;

use crate::terminal::Terminal;

const PASSWORD: &str = "momose-ai:sudo:password";
const ENABLED: &str = "momose-ai:sudo:enabled";
const MAX_PASSWORD: usize = 1024;
const SUDO: &str = "/usr/bin/sudo";

#[derive(Clone, Copy)]
pub enum Action {
    Set,
    Enable,
    Disable,
    Status,
    Clear,
}

pub fn parser() -> impl Parser<Action> {
    let action = |value, name, help| pure(value).to_options().descr(help).command(name);
    let set = action(
        Action::Set,
        "set",
        "Store a password for this Linux login session and turn auto-sudo off",
    );
    let enable = action(
        Action::Enable,
        "enable",
        "Allow automatic sudo in new ai sessions",
    );
    let disable = action(
        Action::Disable,
        "disable",
        "Turn off automatic sudo for new ai sessions",
    );
    let status = action(
        Action::Status,
        "status",
        "Show the automatic sudo setting without reading the password",
    );
    let clear = action(
        Action::Clear,
        "clear",
        "Turn off automatic sudo and remove the password",
    );
    construct!([set, enable, disable, status, clear])
        .to_options()
        .descr("Manage automatic sudo for this Linux login session")
        .command("sudo")
}

// Only use an anonymous login keyring. A UID-wide fallback ring would be
// reachable by processes even after they leave the original session ring.
fn session_ring() -> Result<Option<KeyRing>> {
    let ring = match KeyRing::from_special_id(KeyRingIdentifier::Session, false) {
        Ok(ring) => ring,
        Err(KeyError::KeyDoesNotExist | KeyError::Unknown(libc::EPERM | libc::ENOSYS)) => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let metadata = ring.metadata()?;
    // No search, link, write or setattr permission outside the possessor set.
    Ok(
        (metadata.get_description() == "_ses" && metadata.get_perms().bits() & 0x003c_3f3f == 0)
            .then_some(ring),
    )
}

fn find(ring: KeyRing, name: &str) -> Result<Option<Key>> {
    match ring.search(name) {
        Ok(key) => Ok(Some(key)),
        Err(KeyError::KeyDoesNotExist | KeyError::KeyRevoked | KeyError::KeyExpired) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove(ring: KeyRing, name: &str) -> Result<()> {
    if let Some(key) = find(ring, name)? {
        key.invalidate()?;
    }
    Ok(())
}

fn store(ring: KeyRing, name: &str, data: &[u8]) -> Result<()> {
    // Set permissions before publishing a new key. Linking replaces an old
    // key of the same name and gives the replacement a different serial.
    let private = KeyRing::from_special_id(KeyRingIdentifier::Process, true)?;
    let key = private.add_key(name, data)?;
    key.set_perms(
        KeyPermissionsBuilder::builder()
            .posessor(
                Permission::VIEW
                    | Permission::READ
                    | Permission::WRITE
                    | Permission::SEARCH
                    | Permission::LINK,
            )
            .build(),
    )?;
    ring.link_key(key)?;
    Ok(())
}

pub struct Activation {
    flag: Key,
    password: Key,
}

impl Activation {
    pub fn disable(self) -> Result<()> {
        // Only invalidate the flag used by this launch. A concurrent
        // reconfiguration creates a new flag with a different serial.
        self.flag.invalidate()?;
        Ok(())
    }
}

pub fn activation() -> Result<Option<Activation>> {
    let Some(ring) = session_ring()? else {
        return Ok(None);
    };
    let Some(flag) = find(ring, ENABLED)? else {
        return Ok(None);
    };
    let mut id = [0; 4];
    ensure!(flag.read(&mut id)? == id.len(), "Invalid auto-sudo setting");
    Ok(find(ring, PASSWORD)?
        .filter(|key| key.get_id().as_raw_id().to_ne_bytes() == id)
        .map(|password| Activation { flag, password }))
}

// Drop possession before starting *any* external program, even when
// auto-sudo is disabled or a password might be configured later.
pub fn isolate() -> Result<()> {
    if session_ring()?.is_some() {
        const KEYCTL_JOIN_SESSION_KEYRING: libc::c_long = 1;
        // SAFETY: a null name asks Linux for a new, empty anonymous keyring.
        if unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, 0usize) } == -1 {
            return Err(io::Error::last_os_error()).context("Isolating the sudo keyring");
        }
    }
    Ok(())
}

fn protect_memory() -> Result<()> {
    // SAFETY: PR_SET_DUMPABLE takes an integer flag and no pointers.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error()).context("Protecting sudo credentials");
    }
    Ok(())
}

pub fn manage(action: Action) -> Result<u8> {
    let ring =
        session_ring()?.context("Automatic sudo requires a private Linux session keyring")?;
    match action {
        Action::Set | Action::Enable => {
            protect_memory()?;
            let mut signals = Signals::new([SIGHUP, SIGINT, SIGQUIT, SIGTERM])?;
            let mut tty = Terminal::open()?;
            tty.enter_raw()?;
            let setting = matches!(action, Action::Set);
            if setting {
                tty.line("경고 / WARNING  sudo 비밀번호를 현재 Linux 세션의 커널 키링에 저장합니다. 같은 키링을 공유하는 프로그램은 비밀번호를 읽을 수 있습니다.")?;
            } else {
                tty.line("경고 / WARNING  이 로그인 세션에서 새로 시작하는 모든 ai 작업에 자동 sudo를 허용합니다.")?;
            }
            tty.line("자동 인증을 켜면 에이전트가 별도 승인 없이 관리자 권한으로 파일을 삭제하거나 시스템을 변경할 수 있습니다.\nroot 권한을 얻은 프로그램으로부터 비밀번호를 완전히 보호할 수 없습니다.\n입력한 내용은 화면에 표시되지 않습니다.")?;
            let Some(answer) = input(
                &mut tty,
                &mut signals,
                "계속하려면 yes 입력 [기본값 취소] > ",
            )?
            else {
                return Ok(130);
            };
            if answer.as_slice() != b"yes" {
                tty.line("취소했습니다. 설정은 변경되지 않았습니다.")?;
                return Ok(1);
            }
            if setting {
                let Some(first) = input(&mut tty, &mut signals, "sudo 비밀번호 > ")? else {
                    return Ok(130);
                };
                ensure!(!first.is_empty(), "Empty sudo password");
                let Some(second) = input(&mut tty, &mut signals, "비밀번호 확인 > ")? else {
                    return Ok(130);
                };
                ensure!(first == second, "Passwords do not match");
                store(ring, PASSWORD, &first)?;
                remove(ring, ENABLED)?;
                tty.line("비밀번호를 저장했습니다. 자동 sudo는 꺼져 있습니다. 활성화하려면 ai sudo enable을 실행하세요.")?;
            } else {
                let password = find(ring, PASSWORD)?.context("Run ai sudo set first")?;
                store(ring, ENABLED, &password.get_id().as_raw_id().to_ne_bytes())?;
                tty.line("자동 sudo를 켰습니다. 끄려면 ai sudo disable을 실행하세요.")?;
            }
        }
        Action::Disable | Action::Clear => {
            remove(ring, ENABLED)?;
            if matches!(action, Action::Clear) {
                remove(ring, PASSWORD)?;
                println!("Saved sudo password removed");
            }
            println!("Automatic sudo disabled for new ai sessions");
        }
        Action::Status => {
            let enabled = activation()?.is_some();
            let stored = find(ring, PASSWORD)?.is_some();
            println!(
                "Automatic sudo {} (password {})",
                if enabled { "enabled" } else { "disabled" },
                if stored { "set" } else { "unset" }
            );
        }
    }
    Ok(0)
}

// Only the foreground controlling terminal may answer. Raw mode disables
// echo, and Terminal restores it on every exit path, including cancellation.
fn input(
    tty: &mut Terminal,
    signals: &mut Signals,
    prompt: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    tty.text(prompt)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_PASSWORD));
    let mut key = Zeroizing::new([0; 1]);
    loop {
        if signals.pending().next().is_some() {
            return Ok(None);
        }
        if tty.read(&mut *key)? == 0 {
            continue;
        }
        match key[0] {
            b'\r' | b'\n' => {
                tty.write(b"\r\n")?;
                return Ok(Some(bytes));
            }
            0x03 | 0x04 => return Ok(None),
            0x08 | 0x7f => {
                if let Some(i) = bytes.iter().rposition(|b| b & 0xc0 != 0x80) {
                    bytes.truncate(i);
                }
            }
            0x15 => bytes.clear(),
            0x20..=0xff if bytes.len() < MAX_PASSWORD => bytes.push(key[0]),
            _ => bail!("Unsupported input or password too long"),
        }
    }
}

// Start in the new PTY's session leader. Replacing this process with Bash
// preserves the controlling TTY, session ID, and PID used by sudo timestamps.
pub fn start_bash(rc: &Path) -> Result<u8> {
    // SAFETY: these calls only query the current process and standard input.
    ensure!(
        unsafe { libc::tcgetsid(libc::STDIN_FILENO) == libc::getpid() },
        "Expected a fresh Bash terminal"
    );
    protect_memory()?;
    let sudo = Path::new(SUDO);
    let metadata = sudo.metadata().context("Checking /usr/bin/sudo")?;
    ensure!(
        metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "Expected a root-owned /usr/bin/sudo without group or other write access"
    );
    let active = activation()?.context("Automatic sudo is disabled")?;
    {
        let mut password = Zeroizing::new([0; MAX_PASSWORD + 1]);
        let len = active.password.read(&mut *password)?;
        ensure!(
            len > 0 && len <= MAX_PASSWORD,
            "Invalid sudo password length"
        );
        password[len] = b'\n';
        isolate()?;
        validate(sudo, &password[..=len])?;
    }

    // Refresh an existing ticket only. Never keep a copy of the password
    // around to reauthenticate, or send input to a terminal prompt.
    private_command(Path::new("/bin/sh"))
        .args([
            "-c",
            "while /bin/sleep 30 && /usr/bin/sudo -n -v; do :; done",
        ])
        .spawn()
        .context("Starting the sudo timestamp refresh")?;
    Err(Command::new("/bin/bash")
        .arg("--noprofile")
        .arg("--rcfile")
        .arg(rc)
        .arg("-i")
        .exec())
    .context("Starting Bash after sudo validation")
}

fn private_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn validate(sudo: &Path, password_line: &[u8]) -> Result<()> {
    // A fixed executable and isolated stdin prevent shell aliases, fake
    // prompts, PATH entries and terminal capture from seeing the password.
    let mut child = private_command(sudo)
        .args(["-S", "-p", "", "-v"])
        .stdin(Stdio::piped())
        .spawn()
        .context("Starting sudo validation")?;
    let write = child
        .stdin
        .take()
        .context("Missing sudo stdin")?
        .write_all(password_line);
    let status = child.wait()?;
    ensure!(
        status.success(),
        "sudo authentication failed. Check the password and sudo policy."
    );
    // sudo may close stdin without reading when authentication is unnecessary.
    if let Err(error) = write
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    ensure!(
        private_command(sudo).args(["-n", "-v"]).status()?.success(),
        "sudo cannot reuse authentication on this terminal. Check the sudo timestamp policy."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn validate_only_supplies_input_to_the_first_call() {
        let dir = tempfile::tempdir().unwrap();
        let sudo = dir.path().join("sudo");
        fs::write(
            &sudo,
            r#"#!/bin/sh
set -eu
test "$PATH" = /usr/bin:/bin
test -z "${HOME+x}" && test -z "${SUDO_ASKPASS+x}" || exit 4
if [ "$1" = "-S" ]; then
    test "$#" = 4 && test "$2" = "-p" && test -z "$3" && test "$4" = "-v" || exit 5
    IFS= read -r line
    if IFS= read -r extra; then exit 6; fi
    test "$line" = ' dummy $value '
else
    test "$#" = 2 && test "$1" = "-n" && test "$2" = "-v" || exit 7
    if IFS= read -r extra; then exit 8; fi
    test ! -e "$0.deny-cache"
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&sudo, Permissions::from_mode(0o700)).unwrap();
        let password = b" dummy $value \n";
        validate(&sudo, password).unwrap();
        let error = validate(&sudo, b"incorrect\n").unwrap_err().to_string();
        assert!(error.contains("authentication failed"));
        assert!(!error.contains("incorrect"));
        fs::write(sudo.with_extension("deny-cache"), b"").unwrap();
        let error = validate(&sudo, password).unwrap_err().to_string();
        assert!(error.contains("cannot reuse"));
    }
}
