use crate::error::{PluginError, Result};
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    pub acp_cmd: String,
    #[serde(default)]
    pub model: String,
    pub target_lang: String,
    pub prompt: String,
    pub first_batch_size: usize,
    pub batch_size: usize,
    #[serde(default)]
    pub auto_start: bool,
    pub pause_until_ready: bool,
    pub show_osd: bool,
    #[serde(default)]
    pub cache_dir: PathBuf,
    pub ffmpeg_bin: String,
}

fn config_path() -> Result<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("mpv/script-opts/mpv_sub_translate.toml"));
        }
    }
    let home = env::var("HOME").map_err(|_| PluginError::Config("HOME is not set".into()))?;
    Ok(PathBuf::from(home).join(".config/mpv/script-opts/mpv_sub_translate.toml"))
}

fn resolve_cache_dir() -> Result<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("mpv-sub-translate"));
        }
    }
    let home = env::var("HOME")
        .map_err(|_| PluginError::Config("HOME is not set and cache_dir is empty".into()))?;
    Ok(PathBuf::from(home).join(".cache/mpv-sub-translate"))
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let content = fs::read_to_string(&path)
            .map_err(|e| PluginError::Config(format!("cannot read {}: {e}", path.display())))?;

        let mut cfg = toml::from_str::<Self>(&content)
            .map_err(|e| PluginError::Config(format!("invalid TOML in {}: {e}", path.display())))?;

        if cfg.acp_cmd.trim().is_empty() {
            return Err(PluginError::Config("acp_cmd cannot be empty".into()));
        }
        if cfg.target_lang.trim().is_empty() {
            return Err(PluginError::Config("target_lang cannot be empty".into()));
        }
        if cfg.prompt.trim().is_empty() {
            return Err(PluginError::Config("prompt cannot be empty".into()));
        }
        if cfg.first_batch_size == 0 || cfg.batch_size == 0 {
            return Err(PluginError::Config("batch sizes must be > 0".into()));
        }
        if cfg.cache_dir.as_os_str().is_empty() {
            cfg.cache_dir = resolve_cache_dir()?;
        }

        Ok(cfg)
    }
}
