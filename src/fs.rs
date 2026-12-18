//! Reading script files: behind a trait, so tests can substitute it.

use std::collections::HashMap;

pub const MAX_SCRIPT: u64 = 1 << 20;

pub enum Read {
    Ok(String),
    Missing,
    TooBig,
}

pub trait Fs {
    fn read(&self, path: &str) -> Read;
    fn home(&self) -> Option<String>;
    /// Environment variable of the hook process (same environment as the shell): only for finding the script file.
    fn env(&self, name: &str) -> Option<String>;
}

pub struct RealFs;

impl Fs for RealFs {
    fn read(&self, path: &str) -> Read {
        let path = crate::paths::to_native(path);
        match std::fs::metadata(&path) {
            Ok(m) if !m.is_file() => Read::Missing,
            Ok(m) if m.len() > MAX_SCRIPT => Read::TooBig,
            Ok(_) => match std::fs::read(&path) {
                Ok(bytes) => Read::Ok(String::from_utf8_lossy(&bytes).into_owned()),
                Err(_) => Read::Missing,
            },
            Err(_) => Read::Missing,
        }
    }

    fn home(&self) -> Option<String> {
        std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok().map(|h| crate::paths::clean(&h))
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
}

/// In-memory files; keys are compared ignoring case and separator style.
#[derive(Default)]
pub struct MemFs {
    files: HashMap<String, String>,
    vars: HashMap<String, String>,
    pub home: Option<String>,
}

impl MemFs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, path: &str, text: &str) -> Self {
        self.files.insert(key(path), text.to_string());
        self
    }

    pub fn with_env(mut self, name: &str, value: &str) -> Self {
        self.vars.insert(name.to_lowercase(), value.to_string());
        self
    }
}

fn key(path: &str) -> String {
    crate::paths::clean(&crate::paths::to_native(path)).to_lowercase()
}

impl Fs for MemFs {
    fn read(&self, path: &str) -> Read {
        match self.files.get(&key(path)) {
            Some(t) if t.len() as u64 > MAX_SCRIPT => Read::TooBig,
            Some(t) => Read::Ok(t.clone()),
            None => Read::Missing,
        }
    }

    fn home(&self) -> Option<String> {
        self.home.clone()
    }

    fn env(&self, name: &str) -> Option<String> {
        self.vars.get(&name.to_lowercase()).cloned()
    }
}
