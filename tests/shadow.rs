//! Decision log. Shadow mode: the binary stays silent, the decision goes to the log; bare `Bash`/`PowerShell` dropped
//! from `allow`. Live mode: the decision is given and logged too.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SETTINGS: &str = r#"{"permissions":{
  "allow": ["Bash", "PowerShell", "Bash(git status*)"],
  "ask":   ["Bash(git push*)"]
}}"#;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cph-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::create_dir_all(dir.join("work")).unwrap();
    std::fs::write(dir.join("config").join("settings.json"), SETTINGS).unwrap();
    dir
}

fn run(dir: &Path, args: &[&str], input: &str) -> (String, String, bool) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_claude-permissions-hook"))
        .args(args)
        .env("CLAUDE_CONFIG_DIR", dir.join("config"))
        .env("CLAUDE_PERMISSIONS_HOOK_HOME", dir.join("data"))
        .env_remove("CLAUDE_PROJECT_DIR")
        .env("TEMP", dir.join("tmp"))
        .env("TMP", dir.join("tmp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned(), out.status.success())
}

fn input(dir: &Path, command: &str) -> String {
    serde_json::json!({
        "session_id": "sess-1", "hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": command}, "cwd": dir.join("work").to_string_lossy(),
    })
    .to_string()
}

fn log(dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("data").join("shadow.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn shadow_is_silent_and_logs() {
    let dir = temp_dir("shadow");
    let cases = [
        ("git status", "allow"),
        ("ls -la", "silent"),
        ("git status; ls", "split"),
        ("git status; ls", "split"), // repeat: the loop guard is off in shadow mode
        ("git push", "ask"),
    ];
    for (cmd, _) in &cases {
        let (stdout, stderr, ok) = run(&dir, &["--shadow"], &input(&dir, cmd));
        assert!(ok && stdout.is_empty() && stderr.is_empty(), "{cmd}: {stdout} {stderr}");
    }
    let (stdout, _, ok) = run(&dir, &["--shadow"], "{not json");
    assert!(ok && stdout.is_empty());

    let lines = log(&dir);
    assert_eq!(lines.len(), cases.len() + 1);
    for (l, (cmd, cat)) in lines.iter().zip(&cases) {
        assert_eq!(l["command"], *cmd);
        assert_eq!(l["decision"], *cat, "{l}");
        assert_eq!(l["tool"], "Bash");
        assert_eq!(l["session_id"], "sess-1");
        assert!(l["ms"].as_f64().unwrap() >= 0.0);
        assert!(l["time"].as_str().unwrap().ends_with('Z'));
    }
    assert_eq!(lines[4]["reason"].as_str().unwrap().contains("ask rule"), true);
    assert_eq!(lines[5]["decision"], "bad-input");
    assert!(lines[5]["command"].is_null());
    // Loop guard memory is untouched.
    assert!(!dir.join("tmp").join("claude-permissions-hook").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shadow_masks_secrets() {
    let dir = temp_dir("shadow-mask");
    let cmd = "git status; docker exec dbbox mysql -u root -ptopsecret box -e \"SELECT 1\"";
    let (stdout, _, ok) = run(&dir, &["--shadow"], &input(&dir, cmd));
    assert!(ok && stdout.is_empty());
    let text = std::fs::read_to_string(dir.join("data").join("shadow.jsonl")).unwrap();
    assert!(!text.contains("topsecret"), "{text}");
    let l = &log(&dir)[0];
    assert_eq!(l["command"], "git status; docker exec dbbox mysql -u root -p*** box -e \"SELECT 1\"");
    assert_eq!(l["decision"], "split");
    assert!(l["reason"].as_str().unwrap().contains("-p***"));
    assert_eq!(l["masked"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_mode_keeps_bare_allow_and_logs() {
    let dir = temp_dir("live");
    let (stdout, _, ok) = run(&dir, &[], &input(&dir, "ls -la"));
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "allow");

    let (stdout, _, _) = run(&dir, &["--no-bare-allow"], &input(&dir, "git status; ls"));
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");

    // The live decisions are logged too, marked `live`.
    let lines = log(&dir);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| l["mode"] == "live"));
    assert_eq!(lines[0]["decision"], "allow");
    assert_eq!(lines[1]["decision"], "split");

    let (stdout, _, _) = run(&dir, &["--bogus"], &input(&dir, "ls"));
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn events_are_logged_without_output() {
    let dir = temp_dir("events");
    let ev = |name: &str, id: Option<&str>, extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "session_id": "sess-1", "hook_event_name": name, "tool_name": "Bash",
            "tool_input": {"command": "rm -rf /x; MY_TOKEN=abc ls"}, "cwd": dir.join("work").to_string_lossy(),
        });
        if let Some(id) = id {
            v["tool_use_id"] = id.into();
        }
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    };
    // The decision line carries tool_use_id too.
    let pre = ev("PreToolUse", Some("toolu_1"), serde_json::json!({}));
    let (stdout, _, _) = run(&dir, &[], &pre);
    assert!(!stdout.is_empty());
    for (input, args) in [
        (ev("PermissionRequest", None, serde_json::json!({"permission_suggestions": []})), &[][..]),
        (ev("PostToolUse", Some("toolu_1"), serde_json::json!({"tool_response": {"stdout": "x"}})), &[][..]),
        (ev("PostToolUseFailure", Some("toolu_2"), serde_json::json!({"error": "e", "is_interrupt": false})), &["--shadow"][..]),
        (ev("PostToolUseFailure", Some("toolu_3"), serde_json::json!({"error": "e", "is_interrupt": true})), &[][..]),
    ] {
        let (stdout, stderr, ok) = run(&dir, args, &input);
        assert!(ok && stdout.is_empty() && stderr.is_empty(), "{stdout} {stderr}");
    }
    let lines = log(&dir);
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["tool_use_id"], "toolu_1");
    assert!(lines[0]["decision"].is_string());
    let events: Vec<&str> = lines[1..].iter().map(|l| l["event"].as_str().unwrap()).collect();
    assert_eq!(events, ["asked", "ran", "failed", "interrupted"]);
    assert!(lines[1]["tool_use_id"].is_null());
    assert_eq!(lines[2]["tool_use_id"], "toolu_1");
    assert!(lines[1..].iter().all(|l| l.get("decision").is_none()));
    assert_eq!(lines[1]["command"], "rm -rf /x; MY_TOKEN='***' ls");
    let _ = std::fs::remove_dir_all(&dir);
}
