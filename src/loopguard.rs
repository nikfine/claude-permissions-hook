//! Loop guard: a repeated "split it"/"could not parse" denial in the same session for the same command → `ask`.
//! State: one file per session with command hashes, one per line. On I/O error the guard silently does nothing.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

pub trait Memory {
    /// Whether this command was already denied in the session; if not, record it.
    fn seen_or_record(&self, session: &str, command: &str) -> bool;
}

pub struct FileMemory {
    pub dir: PathBuf,
}

impl FileMemory {
    pub fn temp() -> Self {
        FileMemory { dir: std::env::temp_dir().join("claude-permissions-hook") }
    }

    fn file(&self, session: &str) -> PathBuf {
        let safe = !session.is_empty() && session.len() <= 100 && session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let name = if safe { session.to_string() } else { format!("{:016x}", fnv(session)) };
        self.dir.join(name)
    }

    fn cleanup(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let now = SystemTime::now();
        for e in entries.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > MAX_AGE));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

impl Memory for FileMemory {
    fn seen_or_record(&self, session: &str, command: &str) -> bool {
        if session.is_empty() {
            return false;
        }
        let file = self.file(session);
        let hash = format!("{:016x}", fnv(command));
        if std::fs::read_to_string(&file).is_ok_and(|t| t.lines().any(|l| l == hash)) {
            return true;
        }
        let fresh = !file.exists();
        if std::fs::create_dir_all(&self.dir).is_ok()
            && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file)
        {
            let _ = writeln!(f, "{hash}");
        }
        if fresh {
            self.cleanup();
        }
        false
    }
}

/// No memory: the guard is off.
pub struct NoMemory;

impl Memory for NoMemory {
    fn seen_or_record(&self, _: &str, _: &str) -> bool {
        false
    }
}

/// FNV-1a 64: stable across builds, unlike `DefaultHasher`.
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
