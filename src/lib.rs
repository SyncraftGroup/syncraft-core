use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    sync::{Arc, OnceLock, RwLock},
};

use serde::{Deserialize, Serialize};

pub mod client;
pub mod download;
pub mod install;
pub mod launcher;
pub mod package;
pub mod paths;
pub mod platform;
pub mod progress;
pub mod version;

pub use progress::{ChannelProgress, ProgressEvent};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("(network) {0}")]
    Network(#[from] reqwest::Error),
    #[error("(io) {0}")]
    IO(#[from] std::io::Error),
    #[error("(parse) {0}")]
    Parse(String),
    #[error("(address) {0}")]
    Address(String),
    #[error("(serialize) {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("(zip) {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("(ui) {0}")]
    UI(#[from] console_info::Error),
    /// The server is rate-limiting us; `Retry-After` is honoured when present.
    #[error("(rate limited) server asked us to retry later")]
    RateLimited(Option<std::time::Duration>),
    /// A range request was answered with a full body, so the download must
    /// fall back to a single stream.
    #[error("(download) server does not support range requests")]
    RangeUnsupported,
    /// A source stopped sending data (or became too slow) and was abandoned.
    #[error("(download) source stalled: {0}")]
    Stalled(String),
    #[error("(other) {0}")]
    Other(String),
}

static CONFIG: OnceLock<ConfigManager> = OnceLock::new();

pub fn config() -> &'static ConfigManager {
    CONFIG.get().expect("config not initialized")
}

pub fn set_config(path: impl Into<PathBuf>) {
    try_set_config(path).expect("failed to load config");
}

/// Fallible variant of [`set_config`], for callers (like the desktop app) that
/// want to recover from a corrupt or unreadable config instead of aborting.
pub fn try_set_config(path: impl Into<PathBuf>) -> Result<(), Error> {
    let manager = ConfigManager::load(path)?;
    CONFIG
        .set(manager)
        .map_err(|_| Error::Other("config already initialized".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Source {
    Default,
    BMCLAPI,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub game_dir: String,
    pub java_paths: HashMap<u8, String>,
    pub selected_source: Source,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            game_dir: ".minecraft".into(),
            java_paths: HashMap::new(),
            selected_source: Source::Default,
        }
    }
}

#[derive(Debug)]
pub struct ConfigManager {
    path: PathBuf,
    config: Arc<RwLock<Config>>,
}

impl ConfigManager {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let config = if path.exists() {
            serde_json::from_str(&std::fs::read_to_string(&path)?)?
        } else {
            Config::default()
        };
        // skip unnecessary init saving
        Ok(Self {
            path,
            config: Arc::new(RwLock::new(config)),
        })
    }

    pub fn save(&self) -> Result<(), Error> {
        let config = self.get();
        if let Some(parent) = self.path.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::File::create(&self.path)?;
        f.write_all(&serde_json::to_string_pretty(&config)?.into_bytes())?;
        Ok(())
    }

    pub fn get(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    pub fn update<F: FnOnce(&mut Config)>(&self, f: F) -> Result<(), Error> {
        {
            let mut config = self.config.write().unwrap();
            f(&mut config);
        }
        self.save()?;
        Ok(())
    }
}
