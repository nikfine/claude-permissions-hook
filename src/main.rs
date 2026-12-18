//! PreToolUse hook on `Bash|PowerShell`. A failure of the hook itself (panic, broken input) → `deny`.
//!
//!   claude-permissions-hook            — live mode; the decision is also logged (`shadow.rs`, `"mode": "live"`)
//!   claude-permissions-hook --shadow   — shadow: silent, the decision only goes to the log
//!   On PermissionRequest / PostToolUse / PostToolUseFailure input (any flags): only an event line in the log
//!   (`asked`, `ran`, `failed`, `interrupted`), no output — what the user answered is read from these at review.
//!   --no-bare-allow                    — bare `Bash`/`PowerShell` in `allow` do not count (always in shadow mode)
//!   --print-default-config             — print the built-in `config.toml` and exit

use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Instant, SystemTime};

use claude_permissions_hook::config::{self, Config};
use claude_permissions_hook::decide::Decision;
use claude_permissions_hook::fs::RealFs;
use claude_permissions_hook::hook::{self, Answer, Call, Mode};
use claude_permissions_hook::loopguard::{FileMemory, NoMemory};
use claude_permissions_hook::shadow;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--print-default-config") {
        print!("{}", config::DEFAULT);
        return;
    }
    if let Some(bad) = args.iter().find(|a| !matches!(a.as_str(), "--shadow" | "--no-bare-allow")) {
        respond(&Decision::Deny(format!("permissions hook: unknown argument {bad:?}; expected --shadow, --no-bare-allow")));
        return;
    }
    let shadow = args.iter().any(|a| a == "--shadow");
    let strip = shadow || args.iter().any(|a| a == "--no-bare-allow");
    let started = Instant::now();
    let time = SystemTime::now();
    let mut buf = Vec::new();
    let (call, answer) = match std::io::stdin().read_to_end(&mut buf) {
        Err(e) => (None, Answer::error("bad-input", format!("permissions hook: cannot read stdin: {e}"))),
        Ok(_) => {
            let text = String::from_utf8_lossy(&buf);
            match Call::parse(text.trim_start_matches('\u{feff}')) {
                Err(e) => (None, Answer::error("bad-input", e)),
                // PermissionRequest / PostToolUse / PostToolUseFailure: log what happened, change nothing, print nothing.
                Ok(call) if call.observed().is_some() => {
                    let line = shadow::event_line(time, &call, call.observed().unwrap_or("other"));
                    if let Some(p) = shadow::log_path() {
                        let _ = shadow::append(&p, &line);
                    }
                    return;
                }
                Ok(call) => {
                    // In shadow mode the loop guard is off: no denials, so no retries either.
                    let mode = Mode { strip_bare_allow: strip };
                    let answer = catch_unwind(AssertUnwindSafe(|| {
                        let config = Config::load(Config::path().as_deref());
                        if shadow {
                            hook::evaluate(&call, &config, &hook::env_files, &RealFs, &NoMemory, mode)
                        } else {
                            hook::evaluate(&call, &config, &hook::env_files, &RealFs, &FileMemory::temp(), mode)
                        }
                    }))
                    .unwrap_or_else(|_| Answer::error("panic", "permissions hook: internal error (panic)".into()));
                    (Some(call), answer)
                }
            }
        }
    };
    // Both modes log the decision: shadow for the comparison, live for reviewing how it works.
    let line = shadow::line(time, call.as_ref(), &answer, started.elapsed().as_secs_f64() * 1000.0, shadow);
    let result = shadow::log_path().ok_or_else(|| "no data directory".to_string()).and_then(|p| shadow::append(&p, &line).map_err(|e| format!("{}: {e}", p.display())));
    if shadow {
        if let Err(e) = result {
            eprintln!("permissions hook (shadow): cannot write the log: {e}");
        }
        return;
    }
    // Live: a log failure must not change the decision.
    respond(&answer.decision);
}

fn respond(d: &Decision) {
    if let Some(out) = hook::output(d) {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
}
