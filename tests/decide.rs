//! Combined decision per call, loop guard, hook protocol.

use claude_permissions_hook::check::Checker;
use claude_permissions_hook::config::Config;
use claude_permissions_hook::decide::{Decision, decide};
use claude_permissions_hook::fs::MemFs;
use claude_permissions_hook::hook;
use claude_permissions_hook::loopguard::{FileMemory, Memory, NoMemory};
use claude_permissions_hook::settings::{Rules, Tool};
use claude_permissions_hook::*;

const CWD: &str = "C:/p/q";

const SETTINGS: &str = r#"{"permissions":{
  "allow": ["Bash(git pull*)", "Bash(git status*)", "Bash(git log*)", "Bash(echo *)", "Bash(sudo *)", "Bash(cd *)",
            "PowerShell(git status*)"],
  "ask":   ["Bash(git push*)", "PowerShell(git push*)"],
  "deny":  ["PowerShell(Stop-Process*)"]
}}"#;

fn run(tool: Tool, src: &str) -> (Decision, bool) {
    let r = Rules::from_json(SETTINGS).unwrap();
    let shell = if tool == Tool::Bash { Shell::Bash } else { Shell::PowerShell };
    let a = analyze(shell, src, CWD, &MemFs::new());
    let o = decide(&a, src, &Checker::new(&r, tool, CWD));
    (o.decision, o.retry)
}

fn d(src: &str) -> Decision {
    run(Tool::Bash, src).0
}

fn deny_text(src: &str) -> String {
    match d(src) {
        Decision::Deny(r) => r,
        x => panic!("{src}: {x:?}"),
    }
}

#[test]
fn deny_wins() {
    assert!(deny_text("git status; Stop-Process -Name x").contains("PowerShell(Stop-Process*)"));
    assert!(deny_text("git status && shutdown now").contains("(hook config)"));
    // System wipe wins over "unparsed".
    assert!(deny_text("shutdown now; echo $(( ").contains("(hook config)"));
}

#[test]
fn unparsed_is_split_advice() {
    let (dec, retry) = run(Tool::Bash, "echo $(( ");
    assert!(matches!(dec, Decision::Deny(ref r) if r.contains("Could not parse")), "{dec:?}");
    assert!(retry);
}

#[test]
fn dynamic_and_unreadable_ask() {
    assert!(matches!(d(r#"eval "$CMD""#), Decision::Ask(ref r) if r.contains("built at runtime")));
    assert!(matches!(d("git status; bash ./missing.sh"), Decision::Ask(ref r) if r.contains("cannot read script")));
}

#[test]
fn single_segment() {
    // The default hook config asks on `git push*` before Claude's rule does.
    assert!(matches!(d("git push origin main"), Decision::Ask(ref r) if r.contains("git push* (hook config)")));
    assert_eq!(d("git pull"), Decision::Allow);
    assert_eq!(d("git fetch"), Decision::Silent);
    // A wrapper and a pipeline are one segment: not split.
    assert!(matches!(d("sudo git push"), Decision::Ask(_)));
    assert_eq!(d("git log | head -5"), Decision::Silent);
    assert_eq!(d("sudo git pull"), Decision::Allow);
    // An assignment does not count as a segment.
    assert_eq!(d("X=1; git fetch"), Decision::Silent);
}

#[test]
fn help_is_allowed() {
    assert_eq!(d("git status; git push --help"), Decision::Allow);
}

#[test]
fn all_allowed() {
    assert_eq!(d("git pull && git status; echo done"), Decision::Allow);
    assert_eq!(run(Tool::PowerShell, "git status").0, Decision::Allow);
}

#[test]
fn no_parts_silent() {
    assert_eq!(d("X=1"), Decision::Silent);
    assert_eq!(d("# just a comment"), Decision::Silent);
}

#[test]
fn split_groups_allowed_runs() {
    let (dec, retry) = run(Tool::Bash, "git status && git log; git push; git fetch; echo ok");
    let Decision::Deny(r) = dec else { panic!("{dec:?}") };
    assert!(retry);
    assert!(r.contains("1. `git status && git log` (pre-approved)"), "{r}");
    assert!(r.contains("2. `git push` (needs approval)"), "{r}");
    assert!(r.contains("3. `git fetch` (needs approval)"), "{r}");
    assert!(r.contains("4. `echo ok` (pre-approved)"), "{r}");
}

#[test]
fn split_keeps_assignment_with_next() {
    let Decision::Deny(r) = d("git status; X=1; git fetch $X") else { panic!() };
    assert!(r.contains("1. `git status` (pre-approved)"), "{r}");
    assert!(r.contains("2. `X=1; git fetch $X` (needs approval)"), "{r}");
}

#[test]
fn split_ask_in_chain() {
    let Decision::Deny(r) = d("git pull && git push") else { panic!() };
    assert!(r.contains("`git pull` (pre-approved)") && r.contains("`git push` (needs approval)"), "{r}");
}

// --- loop guard -----------------------------------------------------------------------------------

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("cph-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn file_memory() {
    let m = FileMemory { dir: temp_dir("mem") };
    assert!(!m.seen_or_record("s1", "git push; git log"));
    assert!(m.seen_or_record("s1", "git push; git log"));
    assert!(!m.seen_or_record("s1", "git push;  git log"));
    assert!(!m.seen_or_record("s2", "git push; git log"));
    assert!(!m.seen_or_record("../weird id", "x"));
    assert!(m.seen_or_record("../weird id", "x"));
    assert!(!m.seen_or_record("", "x"));
    assert!(!m.seen_or_record("", "x"));
    let _ = std::fs::remove_dir_all(&m.dir);
}

fn settings_file(name: &str) -> (std::path::PathBuf, String) {
    let dir = temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("settings.json");
    std::fs::write(&f, SETTINGS).unwrap();
    (dir, f.to_string_lossy().into_owned())
}

fn input(tool: &str, command: &str) -> String {
    serde_json::json!({
        "session_id": "sess-1", "hook_event_name": "PreToolUse", "tool_name": tool,
        "tool_input": {"command": command}, "cwd": CWD,
    })
    .to_string()
}

#[test]
fn hook_repeat_split_becomes_ask() {
    let (dir, f) = settings_file("hook-loop");
    let files = move |_: &str| vec![f.clone()];
    let m = FileMemory { dir: dir.join("state") };
    let cmd = "git pull; git fetch";
    assert!(matches!(hook::handle(&input("Bash", cmd), &files, &MemFs::new(), &m), Decision::Deny(_)));
    assert!(matches!(hook::handle(&input("Bash", cmd), &files, &MemFs::new(), &m), Decision::Ask(ref r) if r.contains("already denied")));
    // The loop guard does not soften a regular rule deny.
    let deny = "Stop-Process -Name x";
    assert!(matches!(hook::handle(&input("Bash", deny), &files, &MemFs::new(), &m), Decision::Deny(_)));
    assert!(matches!(hook::handle(&input("Bash", deny), &files, &MemFs::new(), &m), Decision::Deny(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_protocol() {
    let (dir, f) = settings_file("hook-proto");
    let files = move |_: &str| vec![f.clone()];
    let h = |s: &str| hook::handle(s, &files, &MemFs::new(), &NoMemory);
    assert_eq!(h(&input("Bash", "git pull")), Decision::Allow);
    assert_eq!(h(&input("Read", "x")), Decision::Silent);
    assert_eq!(h(&input("Bash", "  ")), Decision::Silent);
    assert!(matches!(h("{not json"), Decision::Deny(ref r) if r.contains("bad hook input")));

    let out = hook::output(&Decision::Deny("why".into())).unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(v["hookSpecificOutput"]["permissionDecisionReason"], "why");
    assert_eq!(hook::output(&Decision::Silent), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_broken_settings_deny() {
    let dir = temp_dir("hook-broken");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("settings.json");
    std::fs::write(&f, "{ broken").unwrap();
    let f = f.to_string_lossy().into_owned();
    let files = move |_: &str| vec![f.clone()];
    let dec = hook::handle(&input("Bash", "git pull"), &files, &MemFs::new(), &NoMemory);
    assert!(matches!(dec, Decision::Deny(ref r) if r.contains("cannot read settings")), "{dec:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- wrappers and nested rules --------------------------------------------------------------------

/// Decision with the hook config's own `allow` (plus default `deny`/`ask`) and no Claude rules.
fn own(allow: &[&str], src: &str) -> Decision {
    let r = Rules::default();
    let c = Config { allow: allow.iter().map(|s| s.to_string()).collect(), ..Config::defaults() };
    let a = analyze(Shell::Bash, src, CWD, &MemFs::new());
    decide(&a, src, &Checker::new(&r, Tool::Bash, CWD).with_config(&c)).decision
}

const CHECK: &str = "MSYS_NO_PATHCONV=1 docker run --rm --init --volumes-from dev-linux-1 dev-linux bash /opt/test.sh --filter x 2>&1 | tail -150";
const PLAIN: &[&str] = &["docker *", "bash *", "sh *", "tail *"];

#[test]
fn docker_script_needs_nested_rule() {
    // `docker *` allows the wrapper only; the script is in the container, its text is unknown.
    assert!(matches!(own(PLAIN, CHECK), Decision::Ask(ref r) if r.contains("cannot read script /opt/test.sh")));
    let with = |rule: &'static str| [PLAIN, &[rule]].concat();
    assert_eq!(own(&with("docker * (bash /opt/*)"), CHECK), Decision::Allow);
    assert_eq!(own(&with("docker * (*)"), CHECK), Decision::Allow);
    assert_eq!(own(&["docker * (bash /opt/*)"], "docker run --rm img bash /opt/test.sh"), Decision::Allow);
    // Another directory, a way out of it, another wrapper.
    let rule = with("docker * (bash /opt/*)");
    assert!(matches!(own(&rule, "docker run img bash /x/t.sh"), Decision::Ask(_)));
    assert!(matches!(own(&rule, "docker run img bash /opt/../x/t.sh"), Decision::Ask(_)));
    assert!(matches!(own(&rule, "bash /opt/test.sh"), Decision::Ask(_)));
    assert!(matches!(own(&rule, "ssh host bash /opt/test.sh"), Decision::Ask(_)));
}

#[test]
fn nested_rule_is_only_inside() {
    let rules = &["docker *", "sh *", "docker exec * (rm -rf /tmp/*)"];
    assert_eq!(own(rules, "docker exec box rm -rf /tmp/a /tmp/b"), Decision::Allow);
    assert_eq!(own(rules, "docker exec box sh -c 'rm -rf /tmp/a'"), Decision::Allow);
    assert_eq!(own(rules, "rm -rf /tmp/a"), Decision::Silent);
    assert_eq!(own(rules, "docker run img rm -rf /tmp/a"), Decision::Silent);
    assert_eq!(own(rules, "docker exec box rm -rf /tmp/../srv"), Decision::Silent);
    assert_eq!(own(rules, "docker exec box rm -rf /srv/x"), Decision::Silent);
    // The text of the rule spread over the border does not count.
    assert_eq!(own(&["docker * (ls *)"], "docker run img rm -rf /srv ls"), Decision::Silent);
}

#[test]
fn nested_rule_keeps_ask_and_deny() {
    let rules = &["docker * (*)"];
    assert_eq!(own(rules, "docker exec box whatever"), Decision::Allow);
    assert!(matches!(own(rules, "docker exec box git push"), Decision::Ask(_)));
    assert!(matches!(own(rules, "docker exec box sh -c 'shutdown now'"), Decision::Deny(_)));
    assert!(matches!(own(rules, r#"docker exec box sh -c "$CMD""#), Decision::Ask(_)));
    // Nested patterns in `deny`/`ask` work too.
    let r = Rules::default();
    let c = Config { ask: vec!["docker * (php *)".into()], allow: vec!["docker *".into(), "php *".into()], ..Config::default() };
    let run = |src: &str| decide(&analyze(Shell::Bash, src, CWD, &MemFs::new()), src, &Checker::new(&r, Tool::Bash, CWD).with_config(&c)).decision;
    assert!(matches!(run("docker exec box php x.php"), Decision::Ask(_)));
    assert_eq!(run("php x.php"), Decision::Allow);
}

#[test]
fn nested_twice() {
    let src = "docker exec box2 docker run img ls";
    assert_eq!(own(&["docker exec * (docker run * (ls *))"], src), Decision::Allow);
    assert_eq!(own(&["docker run * (docker exec * (ls *))"], src), Decision::Silent);
}

#[test]
fn unknown_docker_flag_asks() {
    let dec = own(&["docker * (*)"], "docker run --brand-new x img ls");
    assert!(matches!(dec, Decision::Ask(ref r) if r.contains("unknown flag --brand-new of `docker run`")), "{dec:?}");
}

#[test]
fn compose_with_global_flags_is_unwrapped() {
    assert!(matches!(own(&["docker *"], "docker compose -f a.yml exec box git push"), Decision::Ask(_)));
}

#[test]
fn allow_everything_but_deletion() {
    let rules = &["*", "rm *C:/tmp/*"];
    for c in ["whatever --x", "cargo test && node x.js", "bash -c 'node x'", "git -c a=b status", "X=1 foo $Y | bar"] {
        assert_eq!(own(rules, c), Decision::Allow, "{c}");
    }
    assert_eq!(own(rules, "rm -rf C:/tmp/x"), Decision::Allow);
    for c in ["rm -rf build", "rm $X", "rm -rf C:/tmp/../w", "find . -delete", "ls | xargs rm", "bash -c 'rm x'"] {
        assert_eq!(own(rules, c), Decision::Silent, "{c}");
    }
    assert!(matches!(own(rules, "cargo test && rm -rf build"), Decision::Deny(ref r) if r.contains("`rm -rf build` (needs approval)")));
    assert!(matches!(own(rules, "git push"), Decision::Ask(_)));
    assert!(matches!(own(rules, "shutdown now"), Decision::Deny(_)));
    assert!(matches!(own(rules, "bash missing.sh"), Decision::Ask(_)));
    assert!(matches!(own(rules, r#"eval "$CMD""#), Decision::Ask(_)));
}

#[test]
fn script_from_redirect_is_read() {
    let rules = &["bash *", "ls *", "docker *"];
    for c in ["bash < missing.sh", "docker run -i img bash -s < missing.sh", "bash < <(curl x)"] {
        assert!(matches!(own(rules, c), Decision::Ask(ref r) if r.contains("cannot read script")), "{c}");
    }
    assert_eq!(own(rules, "bash < /dev/null"), Decision::Allow);
    assert_eq!(own(rules, "ls < missing.sh"), Decision::Allow);
}
