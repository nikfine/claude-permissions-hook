//! Decision log. Shadow mode (stage 6): the hook decides nothing and appends the decision it would have made. Live
//! mode (since the replacement, stage 7) appends the decision it gave, so the work stays observable; field `mode`.
//!
//! Data directory: `$CLAUDE_PERMISSIONS_HOOK_HOME` or the platform's local data directory
//! (Windows: `%LOCALAPPDATA%\claude-permissions-hook\data`). The log is `shadow.jsonl` there, one line per call.
//! It holds command texts: secrets in the command and reason are masked (`secrets.rs`, field `masked`), but the
//! log is still private and is not committed to git.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use std::borrow::Cow;

use crate::decide::Decision;
use crate::hook::{Answer, Call};
use crate::secrets;

pub const HOME_ENV: &str = "CLAUDE_PERMISSIONS_HOOK_HOME";
pub const LOG_FILE: &str = "shadow.jsonl";

/// The hook's data directory, absolute. `None`: the platform doesn't provide one.
pub fn home() -> Option<PathBuf> {
    resolve_home(std::env::var_os(HOME_ENV), || directories::ProjectDirs::from("", "", "claude-permissions-hook").map(|d| d.data_local_dir().to_path_buf()))
}

fn resolve_home(var: Option<OsString>, default: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    let home = match var {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => default()?,
    };
    std::path::absolute(home).ok()
}

pub fn log_path() -> Option<PathBuf> {
    home().map(|h| h.join(LOG_FILE))
}

/// A log line. No `call`: the input could not be parsed. `shadow`: the decision was only logged, not given.
pub fn line(time: SystemTime, call: Option<&Call>, answer: &Answer, ms: f64, shadow: bool) -> String {
    let reason = match &answer.decision {
        Decision::Ask(r) | Decision::Deny(r) => Some(r.as_str()),
        _ => None,
    };
    let c = call.cloned().unwrap_or_default();
    let command = c.command().map(secrets::mask);
    let reason = reason.map(secrets::mask);
    let masked = command.as_ref().is_some_and(|m| matches!(m, Cow::Owned(_))) || reason.as_ref().is_some_and(|m| matches!(m, Cow::Owned(_)));
    serde_json::json!({
        "time": rfc3339(time),
        "mode": if shadow { "shadow" } else { "live" },
        "session_id": c.session_id,
        "tool": c.tool_name,
        "cwd": c.cwd,
        "tool_use_id": c.tool_use_id,
        // Where the project settings come from; `corpus-diff --shadow` replays with it (`cwd` may be elsewhere).
        "project_dir": std::env::var("CLAUDE_PROJECT_DIR").ok().filter(|v| !v.is_empty()),
        "command": command,
        "decision": answer.category,
        "reason": reason,
        "masked": masked,
        "ms": (ms * 10.0).round() / 10.0,
        "version": env!("CARGO_PKG_VERSION"),
    })
    .to_string()
}

/// A line for an event that needs no decision (`Call::observed`): Claude asked the user, the command ran or failed.
/// No `decision` field. Joined with the decision line by `tool_use_id`; `asked` has none — by session, command and time.
pub fn event_line(time: SystemTime, call: &Call, event: &str) -> String {
    serde_json::json!({
        "time": rfc3339(time),
        "event": event,
        "session_id": call.session_id,
        "tool": call.tool_name,
        "cwd": call.cwd,
        "tool_use_id": call.tool_use_id,
        "command": call.command().map(secrets::mask),
        "version": env!("CARGO_PKG_VERSION"),
    })
    .to_string()
}

/// Append the line in a single write: parallel sessions write to the same file.
pub fn append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(format!("{line}\n").as_bytes())
}

/// UTC, to milliseconds: `2026-11-27T10:15:30.123Z`, like `timestamp` in transcripts.
pub fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rem) = (secs / 86400, secs % 86400);
    // Days since 1970-01-01 → date (Howard Hinnant's civil_from_days algorithm).
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_millis(951_782_400_123)), "2000-02-29T00:00:00.123Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_secs(1_795_775_730)), "2026-11-27T10:35:30.000Z");
    }

    #[test]
    fn home_from_env_or_default() {
        let d = || Some(PathBuf::from("/default"));
        assert_eq!(resolve_home(Some("x".into()), d), std::path::absolute("x").ok());
        assert_eq!(resolve_home(Some("".into()), d), std::path::absolute("/default").ok());
        assert_eq!(resolve_home(None, || None), None);
    }
}
