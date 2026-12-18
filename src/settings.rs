//! `permissions` rules from Claude Code's standard settings: only `Bash(...)`, `PowerShell(...)` and bare
//! `Bash` / `PowerShell`. Read on every call, no cache.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Bash,
    PowerShell,
}

impl Tool {
    pub fn from_name(name: &str) -> Option<Tool> {
        match name {
            "Bash" => Some(Tool::Bash),
            "PowerShell" => Some(Tool::PowerShell),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub tool: Tool,
    /// `None`: a bare rule, the whole tool.
    pub pattern: Option<String>,
    /// As in the settings: for the denial reason.
    pub text: String,
}

impl Rule {
    pub fn parse(text: &str) -> Option<Rule> {
        let s = text.trim();
        if let Some(tool) = Tool::from_name(s) {
            return Some(Rule { tool, pattern: None, text: s.to_string() });
        }
        let (name, rest) = s.split_once('(')?;
        let tool = Tool::from_name(name)?;
        let pattern = rest.strip_suffix(')')?;
        Some(Rule { tool, pattern: Some(pattern.to_string()), text: s.to_string() })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    pub deny: Vec<Rule>,
    pub ask: Vec<Rule>,
    pub allow: Vec<Rule>,
}

impl Rules {
    /// One settings file. Error: broken JSON or malformed `permissions`.
    pub fn from_json(text: &str) -> Result<Rules, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let mut rules = Rules::default();
        let Some(perms) = v.get("permissions") else { return Ok(rules) };
        for (key, list) in [("deny", &mut rules.deny), ("ask", &mut rules.ask), ("allow", &mut rules.allow)] {
            let Some(items) = perms.get(key) else { continue };
            let items = items.as_array().ok_or_else(|| format!("permissions.{key} is not an array"))?;
            for item in items {
                let s = item.as_str().ok_or_else(|| format!("permissions.{key}: not a string: {item}"))?;
                list.extend(Rule::parse(s));
            }
        }
        Ok(rules)
    }

    pub fn merge(&mut self, other: Rules) {
        self.deny.extend(other.deny);
        self.ask.extend(other.ask);
        self.allow.extend(other.allow);
    }
}

/// Where the settings live: the parts that depend on the process environment.
#[derive(Clone, Debug, Default)]
pub struct Locations {
    /// `$CLAUDE_CONFIG_DIR`.
    pub config_dir: Option<String>,
    pub home: Option<String>,
    /// `$CLAUDE_PROJECT_DIR`, otherwise `cwd` from the hook input.
    pub project_dir: Option<String>,
}

impl Locations {
    pub fn from_env(cwd: &str) -> Locations {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
        Locations {
            config_dir: var("CLAUDE_CONFIG_DIR"),
            home: var("HOME").or_else(|| var("USERPROFILE")),
            project_dir: var("CLAUDE_PROJECT_DIR").or_else(|| (!cwd.is_empty()).then(|| cwd.to_string())),
        }
    }

    /// Files in Claude's order: user, project, managed.
    pub fn files(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(dir) = self.config_dir.clone().or_else(|| self.home.as_ref().map(|h| format!("{h}/.claude"))) {
            out.push(format!("{dir}/settings.json"));
        }
        if let Some(p) = &self.project_dir {
            out.push(format!("{p}/.claude/settings.json"));
            out.push(format!("{p}/.claude/settings.local.json"));
        }
        out.push(managed_file().to_string());
        out
    }
}

fn managed_file() -> &'static str {
    if cfg!(windows) {
        "C:/Program Files/ClaudeCode/managed-settings.json"
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    }
}

/// All rules from the files. Missing file: skipped; file present but unreadable or broken: error (fail-closed).
pub fn load(files: &[String]) -> Result<Rules, String> {
    let mut rules = Rules::default();
    let mut seen: Vec<String> = Vec::new();
    for f in files {
        let key = crate::paths::clean(f).to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let text = match std::fs::read_to_string(f) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{f}: {e}")),
        };
        rules.merge(Rules::from_json(&text).map_err(|e| format!("{f}: {e}"))?);
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules() {
        let r = Rules::from_json(r#"{"permissions":{"allow":["Bash","PowerShell(git status*)","Read","Edit(//c/x/**)"],"deny":["Bash(shutdown *)"]}}"#).unwrap();
        assert_eq!(r.allow.len(), 2);
        assert_eq!(r.allow[0].pattern, None);
        assert_eq!(r.allow[1], Rule { tool: Tool::PowerShell, pattern: Some("git status*".into()), text: "PowerShell(git status*)".into() });
        assert_eq!(r.deny[0].pattern.as_deref(), Some("shutdown *"));
        assert!(Rules::from_json("{").is_err());
        assert_eq!(Rules::from_json("{}").unwrap(), Rules::default());
    }

    #[test]
    fn files_order() {
        let l = Locations { config_dir: Some("C:/cfg".into()), home: Some("C:/h".into()), project_dir: Some("C:/p".into()) };
        let f = l.files();
        assert_eq!(&f[..3], ["C:/cfg/settings.json", "C:/p/.claude/settings.json", "C:/p/.claude/settings.local.json"]);
    }
}
