use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::provider::{Auth, Provider};

fn directory() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        && path.is_absolute()
    {
        return Ok(path.join("momose-ai"));
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("Set XDG_CONFIG_HOME or HOME to an absolute path")?;
    Ok(home.join(".config/momose-ai"))
}

fn read(path: &Path) -> Result<Option<Provider>> {
    match fs::read_to_string(path) {
        Ok(value) => value
            .trim()
            .parse()
            .map(Some)
            .map_err(|error| anyhow!("Invalid default provider in {}: {error}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading {}", path.display())),
    }
}

pub fn resolve(explicit: Option<Provider>) -> Result<Provider> {
    if let Some(provider) = explicit {
        return Ok(provider);
    }
    read(&directory()?.join("default-provider"))?
        .context("Choose a provider with --provider or run ai auth login PROVIDER")
}

pub fn update(provider: Provider, action: Auth) -> Result<()> {
    let directory = directory()?;
    fs::create_dir_all(&directory).with_context(|| format!("Creating {}", directory.display()))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("lock"))
        .context("Opening the provider settings lock")?;
    File::lock(&lock).context("Locking the provider settings")?;

    let path = directory.join("default-provider");
    match (action, read(&path)?) {
        (Auth::Login, None) => {
            let mut file = tempfile::NamedTempFile::new_in(&directory)?;
            writeln!(file, "{provider}")?;
            file.as_file().sync_all()?;
            file.persist(&path)
                .map_err(|error| error.error)
                .with_context(|| format!("Saving {}", path.display()))?;
        }
        (Auth::Logout, Some(current)) if current == provider => {
            fs::remove_file(&path)
                .map_err(|error| anyhow!("Removing {}: {error}", path.display()))?;
        }
        _ => {}
    }
    Ok(())
}
