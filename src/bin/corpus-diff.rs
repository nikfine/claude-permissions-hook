//! Stage 5: run the corpus through the hook and draft an allow list.
//!
//!   cargo run --release --bin corpus-diff [-- [corpus/all.jsonl] [--out corpus] [--shadow [FILE]]]
//!
//! `--shadow` (stage 6) also compares with the shadow-mode log (default `shadow.jsonl` in the hook's data
//! directory): live decisions, hook time, mismatches with the replay → `<out>/shadow-mismatch.jsonl`.
//!
//! Settings are the real ones (user, project by the entry's `cwd`, managed), with bare `Bash`/`PowerShell`
//! removed from `allow`. The loop guard is off: every command is like a first call. Scripts are read from disk.
//!
//! Writes to corpus/ (private, outside git):
//! - corpus-diff.jsonl: decision per entry: old guard, new hook, new hook with the draft;
//! - diff-review.jsonl: old one asked/denied/rewrote, new one answered `allow`: manual review;
//! - allow-draft.md, allow-draft.json: draft allow list for review. The hook writes it nowhere.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use claude_permissions_hook::check::{self, Checker, Verdict, delete_items};
use claude_permissions_hook::decide::{CATEGORIES, Decision, Outcome, category, decide};
use claude_permissions_hook::fs::RealFs;
use claude_permissions_hook::settings::{self, Locations, Rule, Rules, Tool};
use claude_permissions_hook::*;
use serde::Deserialize;
use serde_json::json;

/// Draft: a pattern must cover at least this many calls; at most this many lines.
const MIN_CALLS: u64 = 20;
const MAX_DRAFT: usize = 60;
/// "Split it" into this many segments or more: a multi-line agent script (open question in rules.md).
const MANY_SEGMENTS: usize = 5;

/// The subcommand is part of the candidate key only for these tools; for others the key is just the name.
const SUB1: &[&str] = &[
    "git", "gh", "docker", "docker-compose", "npm", "pnpm", "yarn", "cargo", "rustup", "composer", "kubectl", "dotnet",
    "go", "pip", "pip3", "uv", "claude", "winget", "choco", "scoop", "systemctl", "apt", "brew",
];
/// Second subcommand level: `gh pr list`, `docker compose ps`, `git stash list`.
const SUB2: &[(&str, &str)] = &[
    ("gh", "*"),
    ("docker", "compose"),
    ("docker", "image"),
    ("docker", "container"),
    ("docker", "network"),
    ("git", "stash"),
    ("git", "remote"),
    ("git", "worktree"),
];
/// `gh api`: followed by a path, not a subcommand.
const SUB2_EXCEPT: &[(&str, &str)] = &[("gh", "api")];
/// Run arbitrary code or wrap another command: flagged in the draft.
const RUNS_CODE: &[&str] = &[
    "node", "python", "python3", "py", "php", "ruby", "perl", "bash", "sh", "zsh", "pwsh", "powershell", "cmd", "deno",
    "bun", "npx", "sudo", "env", "xargs", "ssh", "wsl", "docker exec", "docker run", "docker compose exec",
    "docker compose run", "kubectl exec", "npm run", "npm exec", "pnpm run", "pnpm exec", "yarn run", "cargo run",
    "go run", "uv run", "invoke-expression", "start-process",
];

#[derive(Deserialize)]
struct Entry {
    id: String,
    tool: String,
    command: String,
    cwd: String,
    #[serde(default = "one")]
    count: u64,
    decision: String,
    #[serde(default)]
    reason: Option<String>,
}

fn one() -> u64 {
    1
}

/// Decision categories for the tables.
const CATS: &[&str] = CATEGORIES;

fn reason(o: &Outcome) -> Option<&str> {
    match &o.decision {
        Decision::Ask(r) | Decision::Deny(r) => Some(r),
        _ => None,
    }
}

/// Reason without the specific command: the rule or kind of denial.
fn reason_group(o: &Outcome) -> String {
    let r = reason(o).unwrap_or_default();
    if let Some(i) = r.find(" rule ") {
        return r[i + 6..].trim_end_matches('.').to_string();
    }
    if let Some(i) = r.find("`: ") {
        let tail = &r[i + 3..];
        return tail.split(" (").next().unwrap_or(tail).trim_end_matches('.').trim().to_string();
    }
    r.chars().take(60).collect()
}

struct Record {
    e: Entry,
    tool: Tool,
    /// `None`: settings could not be read or analysis panicked.
    analysis: Option<Analysis>,
    rules: Option<std::rc::Rc<Rules>>,
    first: &'static str,
    outcome: Option<Outcome>,
}

#[derive(Default)]
struct Candidate {
    /// Calls (weighted by `count`) where the pattern covers at least one unallowed part.
    calls: u64,
    uniq: u64,
    /// Calls this pattern alone turns into `allow` (other parts already allowed).
    alone: u64,
    examples: Vec<String>,
}

struct Args {
    input: String,
    out: String,
    shadow: Option<String>,
}

fn args() -> Args {
    let mut a = Args { input: "corpus/all.jsonl".into(), out: "corpus".into(), shadow: None };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--out" => a.out = it.next().expect("--out DIR"),
            "--shadow" => {
                a.shadow = Some(match it.next_if(|v| !v.starts_with("--")) {
                    Some(v) => v,
                    None => shadow::log_path().expect("no data directory").to_string_lossy().into_owned(),
                })
            }
            s if s.starts_with("--") => panic!("unknown option {s}"),
            _ => a.input = x,
        }
    }
    a
}

fn main() {
    let Args { input, out, shadow: shadow_log } = args();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{out}: {e}"));
    let path = |name: &str| format!("{out}/{name}");
    let reader = BufReader::new(File::open(&input).unwrap_or_else(|e| panic!("{input}: {e}")));
    std::panic::set_hook(Box::new(|_| {}));
    let started = Instant::now();

    // Not `Locations::from_env`: under Claude Code the environment has CLAUDE_PROJECT_DIR of this repository.
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let (config_dir, home) = (var("CLAUDE_CONFIG_DIR"), var("HOME").or_else(|| var("USERPROFILE")));
    let mut settings_cache: HashMap<String, Result<std::rc::Rc<Rules>, String>> = HashMap::new();
    let mut settings_errors: BTreeMap<String, usize> = BTreeMap::new();

    // The live project directory from the shadow log, by the same key as the replay comparison.
    let live_projects: HashMap<(String, String, String), String> = match &shadow_log {
        Some(log) => read_shadow(log).into_iter().filter_map(|l| Some(((l.tool, l.command?, l.cwd), l.project_dir?))).collect(),
        None => HashMap::new(),
    };

    let mut records = Vec::new();
    for line in reader.lines() {
        let line = line.expect("read");
        if line.is_empty() {
            continue;
        }
        let e: Entry = serde_json::from_str(&line).expect("json");
        let tool = if e.tool == "PowerShell" { Tool::PowerShell } else { Tool::Bash };
        let live_project = if live_projects.is_empty() {
            None
        } else {
            live_projects.get(&(e.tool.clone(), secrets::mask(&e.command).into_owned(), e.cwd.clone())).cloned()
        };
        let project = live_project.or_else(|| project_dir(&e.cwd, home.as_deref()));
        let rules = settings_cache
            .entry(project.clone().unwrap_or_default().to_lowercase())
            .or_insert_with(|| {
                let loc = Locations { config_dir: config_dir.clone(), home: home.clone(), project_dir: project.clone() };
                settings::load(&loc.files()).map(|mut r| {
                    r.allow.retain(|rule| rule.pattern.is_some());
                    std::rc::Rc::new(r)
                })
            })
            .clone();
        let rules = match rules {
            Ok(r) => r,
            Err(err) => {
                *settings_errors.entry(err).or_default() += 1;
                records.push(Record { e, tool, analysis: None, rules: None, first: "settings-error", outcome: None });
                continue;
            }
        };
        let shell = if tool == Tool::Bash { Shell::Bash } else { Shell::PowerShell };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let a = analyze(shell, &e.command, &e.cwd, &RealFs);
            let out = decide(&a, &e.command, &Checker::new(&rules, tool, &e.cwd));
            (a, out)
        }));
        match result {
            Ok((a, out)) => {
                let first = category(&out);
                records.push(Record { e, tool, analysis: Some(a), rules: Some(rules), first, outcome: Some(out) });
            }
            Err(_) => records.push(Record { e, tool, analysis: None, rules: Some(rules), first: "panic", outcome: None }),
        }
    }
    let analyzed = started.elapsed().as_secs_f64();

    // --- allow candidates ----------------------------------------------------------------------
    let mut cands: HashMap<(u8, String), (Tool, String, Candidate)> = HashMap::new();
    let mut uncovered: BTreeMap<String, u64> = BTreeMap::new();
    for r in &records {
        let (Some(a), Some(rules)) = (&r.analysis, &r.rules) else { continue };
        if !matches!(r.first, "silent" | "split") {
            continue;
        }
        let checker = Checker::new(rules, r.tool, &r.e.cwd);
        let mut keys: Vec<(String, String)> = Vec::new();
        let mut all_covered = true;
        for c in a.commands() {
            if checker.check(c) != Verdict::Unknown {
                continue;
            }
            match candidate_key(c, r.tool) {
                Ok(k) => {
                    let ex = example(c);
                    let slot = &mut cands.entry((r.tool as u8, k.0.clone())).or_insert_with(|| (r.tool, k.1.clone(), Candidate::default())).2;
                    if slot.examples.len() < 3 && !slot.examples.contains(&ex) {
                        slot.examples.push(ex);
                    }
                    if !keys.iter().any(|x| x.0 == k.0) {
                        keys.push(k);
                    }
                }
                Err(why) => {
                    all_covered = false;
                    let key = if why.starts_with("option") { format!("{why}: {} {}", r.e.tool, c.base_name()) } else { why.to_string() };
                    *uncovered.entry(key).or_default() += r.e.count;
                }
            }
        }
        for (k, _) in &keys {
            let slot = &mut cands.get_mut(&(r.tool as u8, k.clone())).expect("candidate").2;
            slot.calls += r.e.count;
            slot.uniq += 1;
            if all_covered && keys.len() == 1 {
                slot.alone += r.e.count;
            }
        }
    }

    // Overlap with ask/deny: the pattern head plus a hole matches a rule from the settings.
    let any_rules = records.iter().find_map(|r| r.rules.clone()).unwrap_or_default();
    let overlap = |pattern: &str| -> Option<String> {
        let stem = pattern.strip_suffix(" *").unwrap_or(pattern);
        let probe = format!("{stem} {}", pattern::HOLE);
        any_rules
            .deny
            .iter()
            .chain(&any_rules.ask)
            .find(|r| r.pattern.as_deref().is_some_and(|p| pattern::matches(p, &probe, pattern::Holes::Any, true) || pattern::matches(p, stem, pattern::Holes::Any, true)))
            .map(|r| r.text.clone())
    };

    let mut sorted: Vec<_> = cands.into_values().collect();
    // Tool last: `Bash(git log *)` and `PowerShell(git log *)` can tie, and the map order is random.
    sorted.sort_by(|a, b| b.2.calls.cmp(&a.2.calls).then(a.1.cmp(&b.1)).then((a.0 as u8).cmp(&(b.0 as u8))));
    let mut draft = Vec::new();
    let mut excluded = Vec::new();
    for (tool, pattern, c) in &sorted {
        if c.calls < MIN_CALLS {
            break;
        }
        if let Some(rule) = overlap(pattern) {
            excluded.push((tool, pattern, c, rule));
        } else if draft.len() < MAX_DRAFT {
            draft.push((*tool, pattern.clone(), c));
        }
    }

    // --- second run: with the draft in allow ---------------------------------------------------
    let draft_rules: Vec<Rule> = draft.iter().map(|(t, p, _)| Rule { tool: *t, pattern: Some(p.clone()), text: rule_text(*t, p) }).collect();
    let mut with_draft: HashMap<*const Rules, Rules> = HashMap::new();
    let mut second: Vec<&'static str> = Vec::with_capacity(records.len());
    for r in &records {
        let (Some(a), Some(rules)) = (&r.analysis, &r.rules) else {
            second.push(r.first);
            continue;
        };
        let extended = with_draft.entry(std::rc::Rc::as_ptr(rules)).or_insert_with(|| {
            let mut x = (**rules).clone();
            x.allow.extend(draft_rules.iter().cloned());
            x
        });
        let out = decide(a, &r.e.command, &Checker::new(extended, r.tool, &r.e.cwd));
        second.push(category(&out));
    }

    // --- output --------------------------------------------------------------------------------
    let mut diff = BufWriter::new(File::create(path("corpus-diff.jsonl")).expect("corpus-diff.jsonl"));
    let mut review = BufWriter::new(File::create(path("diff-review.jsonl")).expect("diff-review.jsonl"));
    let mut table: BTreeMap<(&str, &str), [u64; 3]> = BTreeMap::new(); // (tool, cat) → [uniq, calls, calls with draft]
    let mut cross: BTreeMap<(String, &str), u64> = BTreeMap::new();
    let mut groups: BTreeMap<(&str, String), u64> = BTreeMap::new();
    let (mut many_seg, mut split_calls) = (0u64, 0u64);
    let mut reviewed = 0;
    for (r, after) in records.iter().zip(&second) {
        let t = table.entry((r.e.tool.as_str(), r.first)).or_default();
        t[0] += 1;
        t[1] += r.e.count;
        table.entry((r.e.tool.as_str(), after)).or_default()[2] += r.e.count;
        *cross.entry((r.e.decision.clone(), r.first)).or_default() += 1;
        if let Some(o) = &r.outcome
            && matches!(r.first, "ask" | "deny" | "ask-dynamic" | "ask-script")
        {
            *groups.entry((r.first, reason_group(o))).or_default() += r.e.count;
        }
        if r.first == "split" {
            split_calls += r.e.count;
            if r.analysis.as_ref().is_some_and(|a| a.segments.len() >= MANY_SEGMENTS) {
                many_seg += r.e.count;
            }
        }
        let new_reason = r.outcome.as_ref().and_then(reason);
        writeln!(
            diff,
            "{}",
            json!({ "id": r.e.id, "tool": r.e.tool, "count": r.e.count, "old": r.e.decision, "new": r.first, "with_draft": after, "reason": new_reason })
        )
        .expect("write");
        if r.first == "allow" && matches!(r.e.decision.as_str(), "ask" | "deny" | "rewrite") {
            reviewed += 1;
            let parts: Vec<String> = r.analysis.iter().flat_map(|a| a.commands().map(example)).collect();
            writeln!(
                review,
                "{}",
                json!({ "id": r.e.id, "tool": r.e.tool, "old": r.e.decision, "old_reason": r.e.reason, "command": r.e.command, "cwd": r.e.cwd, "parts": parts })
            )
            .expect("write");
        }
    }

    println!("entries: {}, {:.1} s (analysis {analyzed:.1} s)\n", records.len(), started.elapsed().as_secs_f64());
    for tool in ["Bash", "PowerShell"] {
        println!("{tool}:              commands      calls     with draft");
        for cat in CATS {
            let t = table.get(&(tool, *cat)).copied().unwrap_or_default();
            if t != [0; 3] {
                println!("  {cat:<16} {:>7} {:>10} {:>14}", t[0], t[1], t[2]);
            }
        }
    }
    println!("\n\"split\" into {MANY_SEGMENTS}+ segments: {many_seg} of {split_calls} \"split\" calls");
    println!("(\"split\" and \"unparsed\" become ask when repeated in the same session)");

    println!("\nold guard × new hook (commands):");
    let olds: Vec<String> = {
        let mut v: Vec<String> = cross.keys().map(|k| k.0.clone()).collect();
        v.dedup();
        v
    };
    print!("  {:<10}", "");
    for c in CATS {
        print!("{:>9}", short_cat(c));
    }
    println!();
    for o in &olds {
        print!("  {o:<10}");
        for c in CATS {
            print!("{:>9}", cross.get(&(o.clone(), *c)).copied().unwrap_or(0));
        }
        println!();
    }
    println!("\nold ask/deny/rewrite → new allow: {reviewed} → {out}/diff-review.jsonl");

    println!("\nask/deny reasons (calls):");
    let mut g: Vec<_> = groups.into_iter().collect();
    g.sort_by(|a, b| b.1.cmp(&a.1));
    for ((cat, why), n) in g.iter().take(30) {
        println!("  {n:>5}  {cat:<12} {why}");
    }
    if !settings_errors.is_empty() {
        println!("\nsettings could not be read:");
        for (e, n) in &settings_errors {
            println!("  {n:>5}  {e}");
        }
    }
    let mut uncovered: Vec<(String, u64)> = uncovered.into_iter().collect();
    uncovered.sort_by(|a, b| b.1.cmp(&a.1));
    println!("\nunallowed parts without a candidate (calls, top 15):");
    for (why, n) in uncovered.iter().take(15) {
        println!("  {n:>5}  {why}");
    }

    write_draft(&out, &draft, &excluded, &uncovered);
    println!("\ndraft: {} patterns, {} excluded → {out}/allow-draft.md, {out}/allow-draft.json", draft.len(), excluded.len());

    if let Some(log) = shadow_log {
        shadow_report(&log, &records, &path("shadow-mismatch.jsonl"));
    }
}

#[derive(Deserialize)]
struct ShadowLine {
    #[serde(default)]
    time: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    project_dir: Option<String>,
    decision: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    ms: f64,
}

/// Shadow-mode log: live decisions by category, hook time, mismatches with the replay.
fn read_shadow(log: &str) -> Vec<ShadowLine> {
    let text = std::fs::read_to_string(log).unwrap_or_else(|e| panic!("{log}: {e}"));
    text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn shadow_report(log: &str, records: &[Record], mismatch_file: &str) {
    let lines = read_shadow(log);
    let (first, last) = (lines.iter().map(|l| l.time.as_str()).min().unwrap_or(""), lines.iter().map(|l| l.time.as_str()).max().unwrap_or(""));
    println!("\nshadow log {log}: {} calls, {first} … {last}", lines.len());

    // Secrets in the log are masked, so the corpus key is masked the same way.
    let masked: Vec<String> = records.iter().map(|r| secrets::mask(&r.e.command).into_owned()).collect();
    let replay: HashMap<(&str, &str, &str), &str> =
        records.iter().zip(&masked).map(|(r, m)| ((r.e.tool.as_str(), m.as_str(), r.e.cwd.as_str()), r.first)).collect();
    let mut by_tool: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    let mut ms: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let mut pairs: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    let (mut matched, mut missing) = (0u64, 0u64);
    let mut f = BufWriter::new(File::create(mismatch_file).expect("shadow-mismatch.jsonl"));
    for l in &lines {
        *by_tool.entry((l.tool.as_str(), l.decision.as_str())).or_default() += 1;
        ms.entry(l.tool.as_str()).or_default().push(l.ms);
        let Some(cmd) = l.command.as_deref() else { continue };
        match replay.get(&(l.tool.as_str(), cmd, l.cwd.as_str())) {
            None => missing += 1,
            Some(&again) => {
                matched += 1;
                if again != l.decision {
                    *pairs.entry((l.decision.as_str(), again)).or_default() += 1;
                    writeln!(f, "{}", json!({ "time": l.time, "tool": l.tool, "live": l.decision, "replay": again, "reason": l.reason, "command": cmd, "cwd": l.cwd }))
                        .expect("write");
                }
            }
        }
    }
    for tool in ["Bash", "PowerShell"] {
        let total: u64 = by_tool.iter().filter(|((t, _), _)| *t == tool).map(|(_, n)| n).sum();
        if total == 0 {
            continue;
        }
        println!("  {tool}: {total}");
        for cat in CATS {
            if let Some(n) = by_tool.get(&(tool, *cat)) {
                println!("    {cat:<16} {n:>7} {:>6.1}%", *n as f64 * 100.0 / total as f64);
            }
        }
    }
    println!("  hook time, ms:         p50     p95     p99     max");
    for (tool, v) in &mut ms {
        v.sort_by(f64::total_cmp);
        let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        println!("    {tool:<16} {:>7.1} {:>7.1} {:>7.1} {:>7.1}", q(0.5), q(0.95), q(0.99), v[v.len() - 1]);
    }
    println!("  matched with replay: {matched}, not in corpus: {missing}");
    for ((live, again), n) in &pairs {
        println!("    live {live:<12} → replay {again:<12} {n:>5}");
    }
    println!("  mismatches → {mismatch_file}");
}

/// Without `project_dir` from the shadow log: the nearest directory upward from `cwd` with `.claude/`, not the home
/// directory (its `.claude` holds the user settings); none — `cwd` itself.
fn project_dir(cwd: &str, home: Option<&str>) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    let home = home.map(|h| paths::clean(&h.replace('\\', "/")).to_lowercase());
    let mut dir = std::path::Path::new(cwd);
    loop {
        let here = paths::clean(&dir.to_string_lossy().replace('\\', "/"));
        if home.as_deref() != Some(here.to_lowercase().as_str()) && dir.join(".claude").is_dir() {
            return Some(dir.to_string_lossy().into_owned());
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => return Some(cwd.to_string()),
        }
    }
}

fn short_cat(c: &str) -> &str {
    match c {
        "settings-error" => "settings",
        "ask-dynamic" => "dynamic",
        "ask-script" => "script",
        "unparsed" => "unparsed",
        c => c,
    }
}

fn rule_text(tool: Tool, pattern: &str) -> String {
    format!("{}({pattern})", if tool == Tool::Bash { "Bash" } else { "PowerShell" })
}

/// Key (for comparison) and pattern (for display). Error: why there is no candidate.
fn candidate_key(c: &SimpleCommand, tool: Tool) -> Result<(String, String), &'static str> {
    if delete_items(c, None).is_some() {
        return Err("deletion: a pattern with a path is written by hand");
    }
    let base = c.base_name();
    if base.is_empty() {
        return Err("command name unknown");
    }
    let shown_name = display_name(c).unwrap_or_else(|| base.clone());
    let mut key = vec![base.clone()];
    let mut shown = vec![shown_name];
    if SUB1.contains(&base.as_str()) {
        // The hook also checks `git -C x status` as `git status`; under `-c` it doesn't.
        let start = match check::git_globals(c) {
            Some((i, true)) => i,
            Some((_, false)) => return Err("git -c: allow on the form without options does not apply"),
            None => 0,
        };
        let args = &c.args[start..];
        let Some(sub) = args.first().and_then(subcommand) else { return Err("option or non-word in subcommand position") };
        key.push(sub.to_lowercase());
        shown.push(sub.clone());
        let two = SUB2.iter().any(|(n, s)| *n == base && (*s == "*" || s.eq_ignore_ascii_case(&sub)))
            && !SUB2_EXCEPT.iter().any(|(n, s)| *n == base && s.eq_ignore_ascii_case(&sub));
        if two && let Some(sub2) = args.get(1).and_then(subcommand) {
            key.push(sub2.to_lowercase());
            shown.push(sub2);
        }
    }
    let k = key.join(" ");
    // Bash matches case-sensitively: base name in lowercase, subcommand as written.
    let k = if tool == Tool::Bash { format!("{} {}", key[0], shown[1..].join(" ")).trim().to_string() } else { k };
    let pattern = if tool == Tool::Bash { format!("{k} *") } else { format!("{} *", shown.join(" ")) };
    Ok((k, pattern))
}

/// Looks like a subcommand: a literal word, not an option, not a path.
fn subcommand(w: &Word) -> Option<String> {
    let s = w.literal()?;
    let mut ch = s.chars();
    let ok = s.len() <= 30
        && ch.next().is_some_and(|c| c.is_ascii_alphabetic())
        && ch.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    ok.then_some(s)
}

/// Name as written, without path and extension, original case (for PowerShell).
fn display_name(c: &SimpleCommand) -> Option<String> {
    let lit = c.name.literal()?;
    let file = lit.rsplit(['/', '\\']).next().unwrap_or(&lit);
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if file.len() > ext.len() && file[file.len() - ext.len()..].eq_ignore_ascii_case(ext) {
            return Some(file[..file.len() - ext.len()].to_string());
        }
    }
    Some(file.to_string())
}

fn example(c: &SimpleCommand) -> String {
    let name = display_name(c).unwrap_or_else(|| c.name.display());
    let mut s = std::iter::once(name).chain(c.argv()).collect::<Vec<_>>().join(" ");
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 100 {
        s = s.chars().take(99).collect::<String>() + "…";
    }
    s
}

fn runs_code(pattern: &str) -> bool {
    let stem = pattern.strip_suffix(" *").unwrap_or(pattern).to_lowercase();
    RUNS_CODE.iter().any(|r| stem == *r || stem.starts_with(&format!("{r} ")))
}

fn md(s: &str) -> String {
    s.replace('|', "\\|").replace('`', "'")
}

fn write_draft(out: &str, draft: &[(Tool, String, &Candidate)], excluded: &[(&Tool, &String, &Candidate, String)], uncovered: &[(String, u64)]) {
    let mut f = BufWriter::new(File::create(format!("{out}/allow-draft.md")).expect("allow-draft.md"));
    let w = &mut f;
    writeln!(w, "# Allow list draft\n").unwrap();
    writeln!(
        w,
        "Generated by `corpus-diff` from the corpus. Patterns covering at least {MIN_CALLS} calls, at most {MAX_DRAFT}. \
         \"Calls\": where the pattern covers at least one unallowed part; \"Alone\": where it alone makes the call `allow`. \
         ⚠: runs arbitrary code or wraps a command: the inner command is checked separately, but the launch \
         itself is allowed as a whole.\n"
    )
    .unwrap();
    writeln!(w, "| # | Rule | Calls | Commands | Alone | | Examples |").unwrap();
    writeln!(w, "|---|---|---:|---:|---:|---|---|").unwrap();
    for (i, (tool, p, c)) in draft.iter().enumerate() {
        let warn = if runs_code(p) { "⚠" } else { "" };
        let ex = c.examples.iter().map(|e| format!("`{}`", md(e))).collect::<Vec<_>>().join("<br>");
        writeln!(w, "| {} | `{}` | {} | {} | {} | {warn} | {ex} |", i + 1, rule_text(*tool, p), c.calls, c.uniq, c.alone).unwrap();
    }
    if !excluded.is_empty() {
        writeln!(w, "\n## Excluded: overlap with ask/deny\n").unwrap();
        for (tool, p, c, rule) in excluded {
            writeln!(w, "- `{}`: {} calls, overlaps with `{rule}`", rule_text(**tool, p), c.calls).unwrap();
        }
    }
    writeln!(w, "\n## No candidate\n").unwrap();
    for (why, n) in uncovered {
        writeln!(w, "- {why}: {n} calls").unwrap();
    }
    let list: Vec<String> = draft.iter().map(|(t, p, _)| rule_text(*t, p)).collect();
    let json = serde_json::to_string_pretty(&json!({ "permissions": { "allow": list } })).unwrap();
    writeln!(w, "\n## Settings fragment\n\n```json\n{json}\n```").unwrap();
    std::fs::write(format!("{out}/allow-draft.json"), json + "\n").expect("allow-draft.json");
}
