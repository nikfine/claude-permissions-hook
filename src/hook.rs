//! PreToolUse protocol: input is JSON on stdin, response is `hookSpecificOutput` JSON or nothing (silent).

use serde::Deserialize;

use crate::check::Checker;
use crate::config::Config;
use crate::decide::{Decision, Outcome, category, decide};
use crate::fs::Fs;
use crate::loopguard::Memory;
use crate::model::Shell;
use crate::settings::{self, Tool};

/// Call from the hook input: what is needed for the decision and the log.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Call {
    #[serde(default)]
    pub session_id: String,
    pub tool_name: String,
    #[serde(default)]
    tool_input: ToolInput,
    #[serde(default)]
    pub cwd: String,
    /// `PreToolUse` (or empty) — a decision is needed; other events are only logged (`Call::observed`).
    #[serde(default)]
    pub hook_event_name: String,
    /// Joins the events of one tool call; `PermissionRequest` has none.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// `PostToolUseFailure`: the user interrupted the command.
    #[serde(default)]
    pub is_interrupt: Option<bool>,
}

#[derive(Deserialize, Clone, Debug, Default)]
struct ToolInput {
    command: Option<String>,
}

impl Call {
    pub fn parse(input: &str) -> Result<Call, String> {
        serde_json::from_str(input).map_err(|e| format!("permissions hook: bad hook input: {e}"))
    }

    /// What happened to the call, for an event that needs no decision: `asked` (Claude shows its permission dialog),
    /// `ran`, `failed`, `interrupted`. `None`: `PreToolUse`, a decision is needed.
    pub fn observed(&self) -> Option<&'static str> {
        match self.hook_event_name.as_str() {
            "" | "PreToolUse" => None,
            "PermissionRequest" => Some("asked"),
            "PostToolUse" => Some("ran"),
            "PostToolUseFailure" if self.is_interrupt == Some(true) => Some("interrupted"),
            "PostToolUseFailure" => Some("failed"),
            _ => Some("other"),
        }
    }

    pub fn command(&self) -> Option<&str> {
        self.tool_input.command.as_deref()
    }
}

/// Decision and its category (`decide::CATEGORIES`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub decision: Decision,
    pub category: &'static str,
}

impl Answer {
    fn of(out: Outcome) -> Self {
        Answer { category: category(&out), decision: out.decision }
    }

    pub fn error(category: &'static str, reason: String) -> Self {
        Answer { decision: Decision::Deny(reason), category }
    }
}

/// Where to take settings from: a list of files by the input's `cwd`.
pub type SettingsFiles<'a> = &'a dyn Fn(&str) -> Vec<String>;

/// How to read settings.
#[derive(Clone, Copy, Default)]
pub struct Mode {
    /// Drop bare `Bash`/`PowerShell` from `allow`: shadow mode, while they are in settings (until stage 7).
    pub strip_bare_allow: bool,
}

/// With the built-in default config.
pub fn handle(input: &str, files: SettingsFiles, fs: &dyn Fs, memory: &dyn Memory) -> Decision {
    match Call::parse(input) {
        Ok(call) => evaluate(&call, &Config::defaults(), files, fs, memory, Mode::default()).decision,
        Err(e) => Decision::Deny(e),
    }
}

pub fn evaluate(call: &Call, config: &Config, files: SettingsFiles, fs: &dyn Fs, memory: &dyn Memory, mode: Mode) -> Answer {
    let Some(tool) = Tool::from_name(&call.tool_name) else { return Answer { decision: Decision::Silent, category: "silent" } };
    let Some(command) = call.command().filter(|c| !c.trim().is_empty()) else {
        return Answer { decision: Decision::Silent, category: "silent" };
    };
    let mut rules = match settings::load(&files(&call.cwd)) {
        Ok(r) => r,
        Err(e) => return Answer::error("settings-error", format!("permissions hook: cannot read settings: {e}")),
    };
    if mode.strip_bare_allow {
        rules.allow.retain(|r| r.pattern.is_some());
    }
    let shell = if tool == Tool::Bash { Shell::Bash } else { Shell::PowerShell };
    let analysis = crate::analyze(shell, command, &call.cwd, fs);
    let checker = Checker::new(&rules, tool, &call.cwd).with_config(config);
    let out = decide(&analysis, command, &checker);
    match out.decision {
        Decision::Deny(reason) if out.retry && memory.seen_or_record(&call.session_id, command) => Answer {
            decision: Decision::Ask(format!(
                "The hook already denied this exact command in this session; asking instead of denying again. {reason}"
            )),
            category: "ask-repeat",
        },
        _ => Answer::of(out),
    }
}

/// Hook response on stdout; `None` — silent.
pub fn output(d: &Decision) -> Option<String> {
    let (decision, reason) = match d {
        Decision::Silent => return None,
        Decision::Allow => ("allow", "all parts match allow rules"),
        Decision::Ask(r) => ("ask", r.as_str()),
        Decision::Deny(r) => ("deny", r.as_str()),
    };
    let v = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        }
    });
    Some(v.to_string())
}

/// Settings files from the process environment.
pub fn env_files(cwd: &str) -> Vec<String> {
    settings::Locations::from_env(cwd).files()
}
