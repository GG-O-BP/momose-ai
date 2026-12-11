use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub const BASH_INIT: &str = include_str!("bash-integration.bash");
pub const BASH_PROMPT: &str = "MOMOSE_AI_BASH_PROMPT";
pub const CWD_REPLY: &str = "MOMOSE_AI_CWD_REPLY";

pub fn open_reply() -> Result<Option<File>> {
    let Some(path) = std::env::var_os(CWD_REPLY) else {
        return Ok(None);
    };
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Opening Bash directory reply")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() == 0,
        "Expected an empty Bash directory reply file"
    );
    Ok(Some(file))
}

pub fn reply_directory(file: &mut File, initial: &Path, current: &Path) -> Result<()> {
    if current != initial {
        file.write_all(current.as_os_str().as_encoded_bytes())?;
        file.write_all(b"\0")?;
    }
    Ok(())
}
