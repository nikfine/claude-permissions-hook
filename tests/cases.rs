//! Table cases from tests/cases/*.toml: `parts` checks the model (stage 2), `expect` the hook decision (stage 4).
//!
//! Rules come from `allow`/`ask`/`deny` at the top of the file: patterns without a tool, applied to both `Bash(...)`
//! and `PowerShell(...)`.

use claude_permissions_hook::check::Checker;
use claude_permissions_hook::decide::{Decision, decide};
use claude_permissions_hook::fs::MemFs;
use claude_permissions_hook::settings::{Rule, Rules, Tool};
use claude_permissions_hook::*;
use serde::Deserialize;

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    case: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    tool: String,
    cwd: String,
    command: String,
    #[serde(default)]
    parts: Vec<String>,
    /// `allow | ask | deny | silent | split`.
    expect: Option<String>,
    /// The parse must contain an "unparsed" part. Otherwise, none.
    #[serde(default)]
    unparsed: bool,
}

fn show(c: &SimpleCommand) -> String {
    let mut s = c.name.display();
    for w in &c.args {
        s.push(' ');
        s.push_str(&w.display());
    }
    s
}

fn both(patterns: &[String]) -> Vec<Rule> {
    patterns.iter().flat_map(|p| ["Bash", "PowerShell"].map(|t| Rule::parse(&format!("{t}({p})")).expect("rule"))).collect()
}

fn label(o: &claude_permissions_hook::decide::Outcome) -> &'static str {
    match o.decision {
        Decision::Allow => "allow",
        Decision::Ask(_) => "ask",
        Decision::Silent => "silent",
        Decision::Deny(_) if o.retry => "split",
        Decision::Deny(_) => "deny",
    }
}

#[test]
fn cases() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cases");
    let mut checked = 0;
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(dir).expect("tests/cases") {
        let path = entry.expect("entry").path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let file: File = toml::from_str(&std::fs::read_to_string(&path).expect("read")).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let rules = Rules { allow: both(&file.allow), ask: both(&file.ask), deny: both(&file.deny) };
        for case in file.case {
            checked += 1;
            if let Err(e) = run_case(&case, &rules) {
                failures.push(format!("[{}] {}: {e}", path.file_name().unwrap_or_default().to_string_lossy(), case.name));
            }
        }
    }
    assert!(checked > 0);
    assert!(failures.is_empty(), "{} of {checked} cases:\n\n{}", failures.len(), failures.join("\n\n"));
}

fn run_case(case: &Case, rules: &Rules) -> Result<(), String> {
    let (shell, tool) = match case.tool.as_str() {
        "Bash" => (Shell::Bash, Tool::Bash),
        "PowerShell" => (Shell::PowerShell, Tool::PowerShell),
        t => return Err(format!("unknown tool {t}")),
    };
    let a = analyze(shell, &case.command, &case.cwd, &MemFs::new());
    let all: Vec<String> = a.commands().map(show).collect();
    for part in &case.parts {
        if !all.contains(part) {
            return Err(format!("no part `{part}` among {all:#?}"));
        }
    }
    let unparsed = a.parts.iter().any(|p| matches!(p.kind, PartKind::Unparsed { .. }));
    if unparsed != case.unparsed {
        return Err(format!("unparsed: {unparsed}, expected {}: {:#?}", case.unparsed, a.parts));
    }
    if let Some(expect) = &case.expect {
        let checker = Checker::new(rules, tool, &case.cwd);
        let o = decide(&a, &case.command, &checker);
        if label(&o) != expect {
            let verdicts: Vec<_> = a.commands().map(|c| (show(c), checker.check(c))).collect();
            return Err(format!("{} instead of {expect}: {:?}\n{verdicts:#?}", label(&o), o.decision));
        }
    }
    Ok(())
}
