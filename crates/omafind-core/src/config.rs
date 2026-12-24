//! `~/.config/omafind/config.toml`: which folders to index and how to behave on battery.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub index: IndexConfig,
    pub power: PowerConfig,
    pub search: SearchConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IndexConfig {
    /// Folders to index (`~` allowed).
    pub folders: Vec<String>,
    /// Folders to index as code, searched with a `code:` prefix.
    pub code: Vec<String>,
    /// Folders inside the above to leave out.
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PowerConfig {
    /// Keep indexing on battery (the default), but not while the power profile is power-saver.
    pub pause_in_power_saver: bool,
    /// Only index while a charger is connected.
    pub wait_for_ac: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            pause_in_power_saver: true,
            wait_for_ac: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SearchConfig {
    /// Minutes without a search after which the daemon unloads the query encoder (0 = keep it loaded).
    pub unload_after_minutes: u64,
    /// `gpu` (default when one is found), or `cpu`.
    pub device: String,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            unload_after_minutes: 10,
            device: "gpu".into(),
        }
    }
}

pub fn path() -> PathBuf {
    crate::paths::config_dir().join("config.toml")
}

impl Config {
    /// The config, or the defaults when there is none yet.
    pub fn load() -> Result<Self> {
        Self::load_from(&path())
    }

    fn load_from(path: &Path) -> Result<Self> {
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        // On one line: the window's footer has room for no more, and toml's own text draws the file over several.
        toml::from_str(&text).map_err(|error| {
            let at = error.span().map_or(0, |span| span.start.min(text.len()));
            let line = text.as_bytes()[..at]
                .iter()
                .filter(|b| **b == b'\n')
                .count()
                + 1;
            let why = error.message().lines().collect::<Vec<_>>().join(", ");
            anyhow::anyhow!("{} line {line}: {why}", crate::paths::tilde(path))
        })
    }

    /// Makes a change on top of what the file says now, since it is edited by hand too, and saves it. A file that can't
    /// be read or parsed is an error and stays as it is.
    pub fn change(change: impl FnOnce(&mut Self)) -> Result<Self> {
        Self::change_in(&crate::paths::config_dir(), change)
    }

    fn change_in(dir: &Path, change: impl FnOnce(&mut Self)) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        // The settings window and daemon can both be saving the same file.
        let directory = std::fs::File::open(dir)?;
        directory.lock()?;
        let path = dir.join("config.toml");
        let mut config = Self::load_from(&path)?;
        change(&mut config);
        let text = format!(
            "# Omafind: local semantic file search. `omafind index <folders>` edits [index]; the rest is by hand.\n\n{}",
            toml::to_string_pretty(&config)?
        );
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(config)
    }

    /// The folders as absolute paths (missing ones dropped).
    pub fn folders(&self) -> Vec<PathBuf> {
        self.index
            .folders
            .iter()
            .map(|f| expand(f))
            .filter(|p| p.is_dir())
            .collect()
    }

    pub fn code_roots(&self) -> Vec<PathBuf> {
        self.index
            .code
            .iter()
            .map(|f| expand(f))
            .filter(|p| p.is_dir())
            .collect()
    }

    pub fn excludes(&self) -> Vec<PathBuf> {
        self.index.exclude.iter().map(|f| expand(f)).collect()
    }

    /// Replaces the folder lists with these (stored `~`-relative).
    pub fn set_folders(&mut self, folders: &[PathBuf], code: &[PathBuf]) {
        self.index.folders = folders.iter().map(|p| crate::paths::tilde(p)).collect();
        self.index.code = code.iter().map(|p| crate::paths::tilde(p)).collect();
    }
}

/// `~/x` → `/home/me/x`.
pub fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
    } else if path == "~" {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
    } else {
        PathBuf::from(path)
    }
}

/// Whether `path` is under one of `excludes`.
pub fn is_excluded(path: &Path, excludes: &[PathBuf]) -> bool {
    excludes.iter().any(|e| path.starts_with(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_round_trip() {
        let config: Config = toml::from_str("[index]\nfolders = [\"~/Pictures\"]\n").unwrap();
        assert_eq!(config.index.folders, vec!["~/Pictures"]);
        assert!(config.power.pause_in_power_saver && !config.power.wait_for_ac);
        assert_eq!(config.search.unload_after_minutes, 10);
        let text = toml::to_string_pretty(&config).unwrap();
        let again: Config = toml::from_str(&text).unwrap();
        assert_eq!(again, config);
    }

    #[test]
    fn simultaneous_changes_keep_both_settings() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                Config::change_in(dir.path(), |c| c.power.wait_for_ac = true).unwrap();
            });
            start.wait();
            Config::change_in(dir.path(), |c| c.set_folders(&["/a".into()], &[])).unwrap();
        });
        let saved = Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert!(saved.power.wait_for_ac);
        assert_eq!(saved.index.folders, ["/a"]);
    }

    #[test]
    fn a_change_keeps_what_was_set_by_hand() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let set = || Config::change_in(dir.path(), |c| c.set_folders(&["/a".into()], &[]));

        // None yet: the defaults, with the change.
        assert_eq!(set().unwrap().index.folders, ["/a"]);

        std::fs::write(&path, "[index]\nexclude = [\"~/Private\"]\n").unwrap();
        set().unwrap();
        let saved = Config::load_from(&path).unwrap();
        assert_eq!(saved.index.exclude, ["~/Private"]);

        let typo = "[index]\nexclude = [\"~/Private\"\n";
        std::fs::write(&path, typo).unwrap();
        // The settings window shows this in its one-line footer.
        let error = format!("{:#}", set().unwrap_err());
        assert!(error.contains("config.toml line 2: "), "{error}");
        assert!(!error.contains('\n'), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), typo);
    }
}
