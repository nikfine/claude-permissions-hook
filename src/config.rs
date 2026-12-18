//! The hook's own rules on top of Claude settings: `config.toml` in the data directory. They are checked before
//! Claude's rules of the same kind and win over them. Decisions: docs/design/shadow-review.md#own-config-on-top-of-claude-settings.

use std::path::{Path, PathBuf};

use serde::Deserialize;

pub const FILE: &str = "config.toml";

/// Built-in default: used when the file is missing or broken.
pub const DEFAULT: &str = include_str!("default-config.toml");

/// Patterns in Claude's syntax without the tool name; they apply to Bash and PowerShell alike.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        for list in [&mut c.deny, &mut c.ask, &mut c.allow] {
            list.retain(|p| !p.trim().is_empty());
        }
        Ok(c)
    }

    /// The built-in default.
    pub fn defaults() -> Config {
        Config::parse(DEFAULT).expect("built-in default config")
    }

    /// The file replaces the default entirely. Missing or broken: as if absent, the default. Read on every call.
    pub fn load(path: Option<&Path>) -> Config {
        path.and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| Config::parse(t.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_else(Config::defaults)
    }

    /// `config.toml` in the hook's data directory (the same as the shadow log).
    pub fn path() -> Option<PathBuf> {
        crate::shadow::home().map(|h| h.join(FILE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parses() {
        let d = Config::defaults();
        assert!(d.deny.iter().any(|p| p == "shutdown*"));
        assert!(d.ask.iter().any(|p| p == "git push*"));
        assert!(d.allow.iter().any(|p| p == "Select-Object *"));
    }

    #[test]
    fn missing_or_broken_is_default() {
        let dir = std::env::temp_dir().join(format!("cph-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(FILE);
        assert_eq!(Config::load(Some(&f)), Config::defaults());
        std::fs::write(&f, "deny = [").unwrap();
        assert_eq!(Config::load(Some(&f)), Config::defaults());
        std::fs::write(&f, "deny = []\nunknown = 1").unwrap();
        assert_eq!(Config::load(Some(&f)), Config::defaults());
        std::fs::write(&f, "\u{feff}ask = [\"curl *\", \"\"]").unwrap();
        assert_eq!(Config::load(Some(&f)), Config { ask: vec!["curl *".into()], ..Config::default() });
        assert_eq!(Config::load(None), Config::defaults());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
