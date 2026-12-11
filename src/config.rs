use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use crate::provider::{Auth, Provider};

pub const LOCAL_API_KEY: &str = "MOMOSE_AI_LOCAL_API_KEY";

#[derive(Default, Deserialize)]
pub struct LocalOptions {
    pub base_url: Option<String>,
    pub model: Option<String>,
}

pub struct LocalConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
}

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

pub fn default_provider() -> Result<Option<Provider>> {
    read(&directory()?.join("default-provider"))
}

pub fn resolve(explicit: Option<Provider>) -> Result<Provider> {
    match explicit {
        Some(provider) => Ok(provider),
        None => default_provider()?
            .context("Choose a provider with --provider or run ai default PROVIDER"),
    }
}

fn lock_directory() -> Result<(PathBuf, File)> {
    let directory = directory()?;
    fs::create_dir_all(&directory).with_context(|| format!("Creating {}", directory.display()))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("lock"))
        .context("Opening the provider settings lock")?;
    File::lock(&lock).context("Locking the provider settings")?;
    Ok((directory, lock))
}

fn save_default(directory: &Path, provider: Provider) -> Result<()> {
    let path = directory.join("default-provider");
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(file, "{provider}")?;
    file.as_file().sync_all()?;
    file.persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("Saving {}", path.display()))?;
    Ok(())
}

pub fn set_default(provider: Provider) -> Result<()> {
    let (directory, _lock) = lock_directory()?;
    save_default(&directory, provider)
}

pub fn update(provider: Provider, action: Auth) -> Result<()> {
    let (directory, _lock) = lock_directory()?;
    let path = directory.join("default-provider");
    match (action, read(&path)?) {
        (Auth::Login, None) => save_default(&directory, provider)?,
        (Auth::Logout, Some(current)) if current == provider => {
            fs::remove_file(&path)
                .map_err(|error| anyhow!("Removing {}: {error}", path.display()))?;
        }
        _ => {}
    }
    Ok(())
}

pub fn local(options: LocalOptions) -> Result<LocalConfig> {
    let path = directory()?.join("local.json");
    let saved: LocalOptions = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("Parsing {}", path.display()))?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => LocalOptions::default(),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    let base_url = options
        .base_url
        .or(saved.base_url)
        .unwrap_or_else(|| "http://127.0.0.1:11434/v1".into());
    let model = options
        .model
        .or(saved.model)
        .with_context(|| format!("Set the local model with --model or in {}", path.display()))?;
    ensure!(!model.trim().is_empty(), "The local model name is empty");
    let api_key = env::var(LOCAL_API_KEY).unwrap_or_default();
    Ok(LocalConfig {
        base_url,
        model: model.trim().into(),
        api_key: (!api_key.is_empty()).then_some(api_key),
    })
}
