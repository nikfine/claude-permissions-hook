//! Matching parts against the hook config and Claude rules: patterns, priority, isolation, deletion normalization.

use claude_permissions_hook::check::{Checker, Verdict, delete_items};
use claude_permissions_hook::config::Config;
use claude_permissions_hook::fs::MemFs;
use claude_permissions_hook::settings::{Rules, Tool};
use claude_permissions_hook::*;

const CWD: &str = "C:/p/q";

fn rules(json: &str) -> Rules {
    Rules::from_json(json).expect("json")
}

const SETTINGS: &str = r#"{"permissions":{
  "allow": ["Bash(git pull*)", "Bash(git status*)", "Bash(git checkout *)", "Bash(echo *)", "Bash(sudo *)",
            "Bash(rm -rf C:/p/*)", "Bash(rm -f C:/p/*)", "PowerShell(Remove-Item -Recurse -Force C:/p/*)",
            "PowerShell(git status*)", "Bash(bash *)"],
  "ask":   ["Bash(git push*)", "PowerShell(git push*)"],
  "deny":  ["Bash(curl * | sh)", "PowerShell(Stop-Process*)"]
}}"#;

/// Hook config for tests of Claude rules: only the default `deny` (system wipe), no own `ask`/`allow`.
fn deny_only() -> Config {
    Config { deny: Config::defaults().deny, ..Config::default() }
}

/// Verdicts for all command parts.
fn verdicts(tool: Tool, src: &str) -> Vec<Verdict> {
    verdicts_with(&deny_only(), &rules(SETTINGS), tool, src)
}

fn verdicts_with(config: &Config, r: &Rules, tool: Tool, src: &str) -> Vec<Verdict> {
    let shell = if tool == Tool::Bash { Shell::Bash } else { Shell::PowerShell };
    let a = analyze(shell, src, CWD, &MemFs::new());
    let ch = Checker::new(r, tool, CWD).with_config(config);
    a.commands().map(|c| ch.check(c)).collect()
}

fn config(toml: &str) -> Config {
    Config::parse(toml).expect("toml")
}

#[test]
fn hook_config_wins_over_claude() {
    let r = rules(r#"{"permissions":{"allow":["Bash(git push*)","Bash(curl *)"],"ask":["Bash(ls *)"],"deny":["Bash(cat *)"]}}"#);
    let c = config(r#"deny = ["curl *"]
ask = ["git push*"]
allow = ["ls *", "cat *", "whoami"]"#);
    // Our deny/ask beat Claude's allow.
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "curl x"), [Verdict::Deny("curl * (hook config)".into())]);
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "git push"), [Verdict::Ask("git push* (hook config)".into())]);
    // Our allow does not beat Claude's ask/deny: Claude applies them anyway.
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "ls -la"), [Verdict::Ask("Bash(ls *)".into())]);
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "cat f"), [Verdict::Deny("Bash(cat *)".into())]);
    // Our allow beats "no rule".
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "whoami"), [Verdict::Allow]);
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "id"), [Verdict::Unknown]);
}

#[test]
fn hook_config_allow_both_shells_and_holes() {
    let r = Rules::default();
    let c = config(r#"allow = ["Select-Object *", "rm -rf C:/p/q/tmp/*"]"#);
    assert_eq!(verdicts_with(&c, &r, Tool::PowerShell, "Get-Date | select-object -First 1")[1], Verdict::Allow);
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "rm -rf tmp/x"), [Verdict::Allow]);
    // A path that cannot be made full matches no allow, ours included.
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "rm -rf C:/p/q/tmp/$D"), [Verdict::Unknown]);
}

fn one(tool: Tool, src: &str) -> Verdict {
    let v = verdicts(tool, src);
    assert_eq!(v.len(), 1, "{src}: {v:?}");
    v[0].clone()
}

#[test]
fn simple_commands() {
    assert_eq!(one(Tool::Bash, "git pull"), Verdict::Allow);
    assert_eq!(verdicts(Tool::Bash, "git pull; git checkout main"), [Verdict::Allow, Verdict::Allow]);
    assert_eq!(one(Tool::Bash, "git log"), Verdict::Unknown);
    assert_eq!(one(Tool::Bash, "git push origin main"), Verdict::Ask("Bash(git push*)".into()));
}

#[test]
fn deny_and_ask_cross_shell() {
    // A PowerShell rule also matches a part that came from Bash.
    assert_eq!(one(Tool::Bash, "Stop-Process -Name x"), Verdict::Deny("PowerShell(Stop-Process*)".into()));
    let v = verdicts(Tool::PowerShell, r#"bash -c "git push""#);
    assert!(v.contains(&Verdict::Ask("Bash(git push*)".into())), "{v:?}");
}

#[test]
fn allow_from_both_shells() {
    // `Bash(git pull*)` also allows `git pull` under PowerShell and inside `sh -c` launched from PowerShell.
    assert_eq!(one(Tool::PowerShell, "git pull"), Verdict::Allow);
    assert_eq!(verdicts(Tool::PowerShell, r#"docker exec box sh -c "git pull""#).last(), Some(&Verdict::Allow));
    assert_eq!(one(Tool::Bash, "git status"), Verdict::Allow);
    // Deletion keeps its canonical form per shell: a Bash `rm -rf` pattern does not match `Remove-Item`.
    assert_eq!(one(Tool::PowerShell, "Remove-Item -Recurse -Force C:/p/x"), Verdict::Allow);
    assert_eq!(one(Tool::PowerShell, "Remove-Item -Force C:/p/x"), Verdict::Unknown);
}

#[test]
fn bare_rule_only_own_tool() {
    let r = rules(r#"{"permissions":{"allow":["Bash"]}}"#);
    let c = deny_only();
    assert_eq!(verdicts_with(&c, &r, Tool::Bash, "anything"), [Verdict::Allow]);
    assert_eq!(verdicts_with(&c, &r, Tool::PowerShell, "anything"), [Verdict::Unknown]);
}

#[test]
fn git_global_options() {
    // ask/deny: also with options before the subcommand.
    let push = Verdict::Ask("Bash(git push*)".into());
    assert_eq!(one(Tool::Bash, "git -C /x push origin main"), push);
    assert_eq!(one(Tool::Bash, "git --no-pager -c user.name=a --git-dir=/x/.git push"), push);
    assert_eq!(one(Tool::PowerShell, "git -C $w push -q -u origin HEAD"), Verdict::Ask("Bash(git push*)".into()));
    // allow: by the form without options.
    assert_eq!(one(Tool::Bash, "git -C /x status --short"), Verdict::Allow);
    assert_eq!(one(Tool::Bash, "git --no-pager -C /x status"), Verdict::Allow);
    // -c and --exec-path change what gets executed: no allow by the form without options.
    assert_eq!(one(Tool::Bash, "git -c core.fsmonitor=evil status"), Verdict::Unknown);
    assert_eq!(one(Tool::Bash, "git --exec-path=/x status"), Verdict::Unknown);
    // Unknown option: parsing stops.
    assert_eq!(one(Tool::Bash, "git --weird status"), Verdict::Unknown);
}

#[test]
fn default_config_deny() {
    assert_eq!(one(Tool::Bash, "shutdown -h now"), Verdict::Deny("shutdown* (hook config)".into()));
    assert!(matches!(one(Tool::PowerShell, "Format-Volume -DriveLetter D"), Verdict::Deny(_)));
    assert!(matches!(one(Tool::Bash, "docker compose down -v"), Verdict::Deny(_)));
    // Inside a wrapper.
    assert!(verdicts(Tool::Bash, "sudo shutdown now").iter().any(|v| matches!(v, Verdict::Deny(_))));
}

#[test]
fn data_is_not_a_command() {
    assert_eq!(one(Tool::Bash, "echo 'shutdown now'"), Verdict::Allow);
    assert_eq!(one(Tool::Bash, "git push --help"), Verdict::Allow);
}

#[test]
fn wrapper_and_inner_both_checked() {
    assert_eq!(verdicts(Tool::Bash, "sudo git pull"), [Verdict::Allow, Verdict::Allow]);
    assert_eq!(verdicts(Tool::Bash, "sudo git push"), [Verdict::Allow, Verdict::Ask("Bash(git push*)".into())]);
}

#[test]
fn unknown_var_cannot_dodge_ask() {
    // `$X` may turn out to be `push`: a match for ask; not for allow `git pull*`.
    let v = verdicts(Tool::Bash, "X=push; git $X");
    assert_eq!(v, [Verdict::Ask("Bash(git push*)".into())]);
}

#[test]
fn variable_name_is_not_a_hole() {
    // `& $exe`: the name comes from the assigned value, not a hole that would match `format *:*`.
    let v = verdicts(Tool::PowerShell, r#"$exe = ".\target\debug\app.exe"; & $exe"#);
    assert_eq!(v, [Verdict::Unknown]);
    let v = verdicts(Tool::PowerShell, r#"$x = "shutdown"; & $x /s"#);
    assert!(matches!(v[..], [Verdict::Deny(_)]), "{v:?}");
}

#[test]
fn delete_normalized() {
    assert_eq!(one(Tool::Bash, "rm -rf build"), Verdict::Allow);
    assert_eq!(one(Tool::Bash, "rm -r -f build"), Verdict::Allow);
    assert_eq!(one(Tool::Bash, r"rm --force --recursive 'C:\p\x'"), Verdict::Allow);
    assert_eq!(one(Tool::Bash, "rm -fr /c/p/x"), if cfg!(windows) { Verdict::Allow } else { Verdict::Unknown });
    // `..` escaping and a second target outside the root: not allowed.
    assert_eq!(one(Tool::Bash, "rm -rf C:/p/../../Windows"), Verdict::Unknown);
    assert_eq!(one(Tool::Bash, "rm -rf C:/p/x C:/Windows"), Verdict::Unknown);
    assert_eq!(one(Tool::PowerShell, r"Remove-Item -Force -Recurse -Path .\x -ErrorAction SilentlyContinue"), Verdict::Allow);
    assert_eq!(one(Tool::PowerShell, r"ri x -r -fo"), Verdict::Allow);
}

#[test]
fn delete_after_cd_is_not_resolved() {
    // Isolation: the directory was set by another operation, so the relative path is not normalized.
    let v = verdicts(Tool::Bash, "cd C:/p/sub && rm -rf build");
    assert_eq!(v[1], Verdict::Unknown);
}

#[test]
fn delete_with_assigned_var_is_not_resolved() {
    let v = verdicts(Tool::Bash, "D=C:/p/x; rm -rf $D");
    assert_eq!(v, [Verdict::Unknown]);
}

#[test]
fn delete_items_text() {
    let a = analyze(Shell::Bash, "rm -Rfv a 'b c'", CWD, &MemFs::new());
    let c = a.commands().next().unwrap();
    assert_eq!(delete_items(c, Some(CWD)).unwrap(), [vec!["rm -rfv C:/p/q/a".to_string()], vec!["rm -rfv C:/p/q/b c".to_string()]]);
    let a = analyze(Shell::Bash, "cmd /c rd /s /q build", CWD, &MemFs::new());
    let rd = a.commands().find(|c| c.base_name() == "rd").unwrap();
    assert_eq!(delete_items(rd, Some(CWD)).unwrap(), [vec!["rd /q /s C:/p/q/build".to_string()]]);
}

#[test]
fn bare_rules() {
    let r = rules(r#"{"permissions":{"allow":["Bash"],"ask":["Bash(git push*)"]}}"#);
    let a = analyze(Shell::Bash, "git log; git push", CWD, &MemFs::new());
    let c = deny_only();
    let ch = Checker::new(&r, Tool::Bash, CWD).with_config(&c);
    let v: Vec<_> = a.commands().map(|c| ch.check(c)).collect();
    assert_eq!(v, [Verdict::Allow, Verdict::Ask("Bash(git push*)".into())]);
}

#[test]
fn gh_graphql_query_is_a_read() {
    let r = rules(r#"{"permissions":{}}"#);
    let mut c = Config::defaults();
    c.allow.push("gh api *".into());
    let v = |src: &str| verdicts_with(&c, &r, Tool::Bash, src);
    // A query with -f: a read, the field-based ask does not fire.
    assert_eq!(v(r#"gh api graphql -f query='query{repository(owner:"o",name:"r"){pullRequest(number:1){title}}}' --jq '.data'"#), [Verdict::Allow]);
    assert_eq!(v(r#"gh api graphql -F owner=o -f query='{ viewer { login } }'"#), [Verdict::Allow]);
    assert_eq!(v(r#"gh api graphql --raw-field=query='query Q { viewer { login } }'"#), [Verdict::Allow]);
    // Writes and what cannot be seen: ask as before.
    let ask = |src: &str| matches!(v(src).as_slice(), [Verdict::Ask(_)]);
    assert!(ask(r#"gh api graphql -f query='mutation { resolveReviewThread(input:{threadId:"x"}) { thread { id } } }'"#));
    assert!(ask(r#"gh api graphql -f query='query { a } mutation { b }'"#));
    assert!(ask("gh api graphql -F query=@q.graphql"));
    assert!(ask("gh api graphql --input body.json"));
    assert!(ask("gh api graphql -X POST -f query='{ viewer { login } }'"));
    assert!(ask(r#"gh api graphql -f query="$Q""#));
    assert!(ask("gh api repos/o/r/issues -f title=x"));
    assert_eq!(v("gh api repos/o/r/pulls"), [Verdict::Allow]);
}
