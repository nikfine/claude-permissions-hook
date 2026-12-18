//! Checks one part against the hook's config and Claude's rules. Decisions: docs/design/rules.md,
//! docs/design/shadow-review.md#own-config-on-top-of-claude-settings.

use std::borrow::Cow;

use crate::config::Config;
use crate::model::*;
use crate::paths;
use crate::pattern::{HOLE, Holes, Pattern, Text};
use crate::settings::{Rule, Rules, Tool};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Reason: the rule.
    Deny(String),
    Ask(String),
    Allow,
    /// Not in `allow`: Claude decides.
    Unknown,
}

pub struct Checker<'a> {
    /// The hook's own rules: checked before Claude's rules of the same kind.
    pub config: Cow<'a, Config>,
    pub rules: &'a Rules,
    /// The invoked tool: its `allow` rules apply.
    pub tool: Tool,
    /// `cwd` from the hook input, `paths::clean`.
    pub cwd: Option<String>,
    ours: Ours,
    claude: Claude,
}

/// The hook config's patterns, prepared once per call; same order as in `Config`.
struct Ours {
    deny: Vec<Own>,
    ask: Vec<Own>,
    allow: Vec<Own>,
}

/// One pattern of the hook config: plain `git log *` or nested `docker * (bash /opt/*)`.
/// Design: docs/design/rules.md#wrappers-and-nested-rules.
struct Own {
    /// Wrappers the command must be inside of, the outermost first; empty for a plain pattern.
    outer: Vec<Pattern>,
    inner: Pattern,
    /// `*` or `(*)`: anything. A bare `*` in `allow` does not cover deletion: it needs a rule with a path.
    any: bool,
}

impl Own {
    fn new(pattern: &str, ignore_case: bool) -> Own {
        let mut rest = pattern.trim();
        let mut outer = Vec::new();
        while let Some((head, tail)) = rest.strip_suffix(')').and_then(|r| r.split_once(" (")) {
            outer.push(Pattern::new(head, ignore_case));
            rest = tail.trim();
        }
        Own { outer, inner: Pattern::new(rest, ignore_case), any: rest == "*" }
    }

    /// `around`: text variants of the wrappers around the command, the outermost first.
    fn hits(&self, texts: &[Text], around: &[Vec<Text>], holes: Holes) -> bool {
        texts.iter().any(|t| self.inner.matches(t, holes)) && inside(&self.outer, around, holes)
    }

    /// The command is a wrapper (`head`: its text without the inner command) that this nested pattern names.
    fn names_wrapper(&self, head: &[Text], around: &[Vec<Text>]) -> bool {
        self.outer.iter().enumerate().any(|(i, p)| head.iter().any(|t| p.matches(t, Holes::Opaque)) && inside(&self.outer[..i], around, Holes::Opaque))
    }
}

/// Every pattern matches one of the wrappers, in the same order; other wrappers may stand in between.
fn inside(outer: &[Pattern], around: &[Vec<Text>], holes: Holes) -> bool {
    let mut rest = around.iter();
    outer.iter().all(|p| rest.any(|w| w.iter().any(|t| p.matches(t, holes))))
}

impl Ours {
    fn new(c: &Config, allow_ci: bool) -> Ours {
        let prep = |list: &[String], ci: bool| list.iter().map(|p| Own::new(p, ci)).collect();
        Ours { deny: prep(&c.deny, true), ask: prep(&c.ask, true), allow: prep(&c.allow, allow_ci) }
    }
}

/// Claude's rule patterns, prepared once per call; index for index with `Rules`. `None`: a bare rule.
struct Claude {
    deny: Vec<Option<Pattern>>,
    ask: Vec<Option<Pattern>>,
    allow: Vec<Option<Pattern>>,
}

impl Claude {
    fn new(r: &Rules, allow_ci: bool) -> Claude {
        let prep = |list: &[Rule], ci: bool| list.iter().map(|r| r.pattern.as_deref().map(|p| Pattern::new(p, ci))).collect();
        Claude { deny: prep(&r.deny, true), ask: prep(&r.ask, true), allow: prep(&r.allow, allow_ci) }
    }
}

impl<'a> Checker<'a> {
    /// With the built-in default config.
    pub fn new(rules: &'a Rules, tool: Tool, cwd: &str) -> Self {
        let cwd = (!cwd.is_empty() && paths::is_absolute(cwd)).then(|| paths::clean(cwd));
        let config = Config::defaults();
        let ci = tool == Tool::PowerShell;
        Checker { ours: Ours::new(&config, ci), claude: Claude::new(rules, ci), config: Cow::Owned(config), rules, tool, cwd }
    }

    pub fn with_config(mut self, config: &'a Config) -> Self {
        self.ours = Ours::new(config, self.tool == Tool::PowerShell);
        self.config = Cow::Borrowed(config);
        self
    }

    pub fn check(&self, c: &SimpleCommand) -> Verdict {
        if c.help {
            return Verdict::Allow;
        }
        let targets = delete_targets(c, self.part_cwd(c).as_deref());
        let delete = targets.is_some();
        let items: Vec<(Vec<String>, Vec<String>)> = match targets {
            Some(items) => items.into_iter().map(|(t, resolved)| (vec![t.clone()], if resolved { vec![t] } else { Vec::new() })).collect(),
            None => {
                let texts = gh_graphql_read(c).unwrap_or_else(|| render(c));
                match git_without_globals(c) {
                    // deny/ask: both forms; allow: the form without options, only if the options don't change behavior.
                    Some((stripped, safe)) => {
                        let all: Vec<String> = texts.iter().chain(&stripped).cloned().collect();
                        vec![(all.clone(), if safe { all } else { texts })]
                    }
                    None => vec![(texts.clone(), texts)],
                }
            }
        };
        let around: Vec<Vec<Text>> = c.wrappers.iter().map(head_texts).collect();
        let head = c.head.as_ref().map(head_texts).unwrap_or_default();
        let verdicts: Vec<Verdict> = items.iter().map(|(texts, allow)| self.item(texts, allow, &around, &head, delete)).collect();
        if let Some(v) = verdicts.iter().find(|v| matches!(v, Verdict::Deny(_))) {
            return v.clone();
        }
        if let Some(v) = verdicts.iter().find(|v| matches!(v, Verdict::Ask(_))) {
            return v.clone();
        }
        if verdicts.iter().all(|v| *v == Verdict::Allow) { Verdict::Allow } else { Verdict::Unknown }
    }

    /// Whether a nested `allow` pattern covers running a script whose text the hook cannot read. Plain patterns
    /// (`bash *`) do not: they count on the script being read. A path with `..` may lead out of the allowed directory.
    pub fn allows_unread(&self, launcher: &SimpleCommand, path: &str) -> bool {
        if launcher.wrappers.is_empty() {
            return false;
        }
        let texts: Vec<Text> = render(launcher).iter().map(|t| Text::new(t)).collect();
        let around: Vec<Vec<Text>> = launcher.wrappers.iter().map(head_texts).collect();
        let up = path.split(['/', '\\']).any(|s| s == "..");
        self.ours.allow.iter().any(|p| !p.outer.is_empty() && (p.any || !up) && p.hits(&texts, &around, Holes::Opaque))
    }

    /// The part's directory is only the original `cwd`: if another operation changed it, it is unknown (isolation).
    fn part_cwd(&self, c: &SimpleCommand) -> Option<String> {
        let cwd = self.cwd.as_ref()?;
        match &c.cwd {
            Cwd::Known(list) if list.len() == 1 && same_path(&list[0], cwd) => Some(cwd.clone()),
            _ => None,
        }
    }

    /// Text variants of one item (name as written and base name): any one matching counts. `allow_texts` are the
    /// variants for `allow` (a subset of `texts`). `around`, `head`: see `Own`.
    fn item(&self, texts: &[String], allow_texts: &[String], around: &[Vec<Text>], head: &[Text], delete: bool) -> Verdict {
        let texts: Vec<Text> = texts.iter().map(|t| Text::new(t)).collect();
        let allow_texts: Vec<Text> = allow_texts.iter().map(|t| Text::new(t)).collect();
        let any = |p: &Pattern| texts.iter().any(|t| p.matches(t, Holes::Any));
        // Order: our deny → Claude deny → our ask → Claude ask → our allow → Claude allow.
        let ours = |pats: &[Own], list: &[String]| pats.iter().position(|p| p.hits(&texts, around, Holes::Any)).map(|i| format!("{} (hook config)", list[i]));
        // deny/ask: rules of both shells, case-insensitive: a command's danger doesn't depend on the shell.
        let hit = |pats: &[Option<Pattern>], rules: &[Rule]| {
            pats.iter()
                .zip(rules)
                .find(|(p, r)| match p {
                    None => r.tool == self.tool,
                    Some(p) => any(p),
                })
                .map(|(_, r)| r.text.clone())
        };
        if let Some(r) = ours(&self.ours.deny, &self.config.deny).or_else(|| hit(&self.claude.deny, &self.rules.deny)) {
            return Verdict::Deny(r);
        }
        if let Some(r) = ours(&self.ours.ask, &self.config.ask).or_else(|| hit(&self.claude.ask, &self.rules.ask)) {
            return Verdict::Ask(r);
        }
        let allows = |p: &Pattern| allow_texts.iter().any(|t| p.matches(t, Holes::Opaque));
        let applies = |p: &&Own| !(delete && p.any && p.outer.is_empty());
        if self.ours.allow.iter().filter(applies).any(|p| p.hits(&allow_texts, around, Holes::Opaque) || p.names_wrapper(head, around)) {
            return Verdict::Allow;
        }
        // allow: patterns of both shells (`git diff`, `grep` mean the same in either; parts inside `sh -c` launched
        // from PowerShell). A bare rule allows only its own tool.
        let allowed = self.claude.allow.iter().zip(&self.rules.allow).any(|(p, r)| match p {
            None => r.tool == self.tool,
            Some(p) => allows(p),
        });
        if allowed { Verdict::Allow } else { Verdict::Unknown }
    }
}

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) { a.eq_ignore_ascii_case(b) } else { a == b }
}

// --- part text ---------------------------------------------------------------------------------

/// Word for matching: a literal as is (quoted if it has whitespace or is empty), non-literal pieces and globs
/// become holes.
pub fn word_text(w: &Word, quote: bool) -> String {
    let mut out = String::new();
    for p in &w.pieces {
        match p {
            Piece::Lit(s) if w.glob => out.extend(s.chars().map(|c| if c == '*' || c == '?' { HOLE } else { c })),
            Piece::Lit(s) => out.push_str(s),
            _ => out.push(HOLE),
        }
    }
    if quote && (out.is_empty() || out.chars().any(char::is_whitespace)) {
        return format!("\"{}\"", out.replace('"', "\\\""));
    }
    out
}

/// Name as written and base name. A non-literal name (`& $exe`) gives only the base name: otherwise a hole in the
/// name position would match any `deny`.
fn names(c: &SimpleCommand) -> Vec<String> {
    names_of(&c.name)
}

fn names_of(name: &Word) -> Vec<String> {
    let base = name.command_base().unwrap_or_default();
    if name.literal().is_none() && !base.is_empty() {
        return vec![base];
    }
    let written = word_text(name, true);
    if base.is_empty() || base == written { vec![written] } else { vec![written, base] }
}

fn render(c: &SimpleCommand) -> Vec<String> {
    render_parts(&c.name, &c.args)
}

fn render_parts(name: &Word, args: &[Word]) -> Vec<String> {
    let args: Vec<String> = args.iter().map(|w| word_text(w, true)).collect();
    names_of(name).into_iter().map(|n| join(&n, &args)).collect()
}

fn head_texts(h: &Head) -> Vec<Text> {
    render_parts(&h.name, &h.args).iter().map(|t| Text::new(t)).collect()
}

/// `git` without global options before the subcommand: `git -C x push` is also checked as `git push`. The second
/// value says whether this form may be checked against `allow`: `-c`, `--config-env`, `--exec-path` set executed
/// commands (`core.fsmonitor`, `core.pager`); under such options `git status` is no longer `git status`. `None`:
/// not git or no options.
fn git_without_globals(c: &SimpleCommand) -> Option<(Vec<String>, bool)> {
    let (i, safe) = git_globals(c)?;
    let args: Vec<String> = c.args[i..].iter().map(|w| word_text(w, true)).collect();
    Some((names(c).into_iter().map(|n| join(&n, &args)).collect(), safe))
}

/// Global `git` options: index of the first argument after them and whether the form without them may be checked
/// against `allow`. `None`: not git or no options.
pub fn git_globals(c: &SimpleCommand) -> Option<(usize, bool)> {
    const VALUE: &[&str] = &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--super-prefix"];
    const FLAG: &[&str] = &[
        "-p", "-P", "--paginate", "--no-pager", "--bare", "--no-replace-objects", "--no-lazy-fetch",
        "--no-optional-locks", "--no-advice", "--literal-pathspecs", "--glob-pathspecs", "--noglob-pathspecs",
        "--icase-pathspecs",
    ];
    const UNSAFE: &[&str] = &["-c", "--config-env", "--exec-path"];
    if c.base_name() != "git" {
        return None;
    }
    let mut i = 0;
    let mut safe = true;
    while let Some(s) = c.args.get(i).and_then(Word::literal) {
        let (opt, inline) = match s.split_once('=') {
            Some((o, _)) if o.starts_with("--") => (o.to_string(), true),
            _ => (s.clone(), false),
        };
        if VALUE.contains(&opt.as_str()) {
            i += if inline { 1 } else { 2 };
        } else if FLAG.contains(&opt.as_str()) || (opt == "--exec-path" && inline) {
            i += 1;
        } else {
            break;
        }
        if UNSAFE.contains(&opt.as_str()) {
            safe = false;
        }
    }
    (i > 0 && i <= c.args.len()).then_some((i, safe))
}

/// `gh api graphql -f query='query { … }'`: a read. Request fields make `gh api` a write for REST (the method becomes
/// POST), but GraphQL is always POST and only a mutation writes. The text is the command without its fields, so the
/// `gh api *-f *`-style `ask` patterns do not fire and `gh api *` allows it. `None` (checked as is) unless all of:
/// `gh api graphql`; every field literal; a `query` field that starts with `query` or `{` and has no `mutation` or
/// `subscription`; no `-F x=@file` (a value from a file), no `--input`, no `-X`/`--method`.
fn gh_graphql_read(c: &SimpleCommand) -> Option<Vec<String>> {
    if c.base_name() != "gh" {
        return None;
    }
    let args: Vec<String> = c.args.iter().map(Word::literal).collect::<Option<_>>()?;
    if args.first().map(String::as_str) != Some("api") || args.get(1).map(String::as_str) != Some("graphql") {
        return None;
    }
    let mut kept: Vec<&Word> = Vec::new();
    let mut query = None;
    let mut i = 2;
    while i < args.len() {
        let a = args[i].as_str();
        // (flag, value, words consumed)
        let field = match a {
            "-f" | "-F" | "--field" | "--raw-field" => args.get(i + 1).map(|v| (a, v.as_str(), 2)),
            _ if a.starts_with("--field=") || a.starts_with("--raw-field=") => a.split_once('=').map(|(f, v)| (f, v, 1)),
            _ if (a.starts_with("-f") || a.starts_with("-F")) && a.len() > 2 => Some((&a[..2], &a[2..], 1)),
            "--input" | "-X" | "--method" => return None,
            _ if a.starts_with("--input=") || a.starts_with("--method=") || (a.starts_with("-X") && a.len() > 2) => return None,
            _ => None,
        };
        match field {
            Some((flag, value, n)) => {
                let (name, v) = value.split_once('=')?;
                if v.starts_with('@') && matches!(flag, "-F" | "--field") {
                    return None;
                }
                if name == "query" {
                    query = Some(v.to_string());
                }
                i += n;
            }
            None => {
                kept.push(&c.args[i]);
                i += 1;
            }
        }
    }
    let q = query?.to_lowercase();
    let q = q.trim_start();
    if !(q.starts_with("query") || q.starts_with('{')) || q.contains("mutation") || q.contains("subscription") {
        return None;
    }
    let rest: Vec<String> = std::iter::once("api".to_string())
        .chain(std::iter::once("graphql".to_string()))
        .chain(kept.iter().map(|w| word_text(w, true)))
        .collect();
    Some(names(c).into_iter().map(|n| join(&n, &rest)).collect())
}

fn join(name: &str, args: &[String]) -> String {
    let mut s = name.to_string();
    for a in args {
        s.push(' ');
        s.push_str(a);
    }
    s
}

// --- deletion ----------------------------------------------------------------------------------

/// Deletion: one item per target, full path, options in one canonical form. `None`: not a deletion.
pub fn delete_items(c: &SimpleCommand, cwd: Option<&str>) -> Option<Vec<Vec<String>>> {
    Some(delete_targets(c, cwd)?.into_iter().map(|(text, _)| vec![text]).collect())
}

/// Like `delete_items`, plus whether the path was resolved to a full one. An unresolved path (variable,
/// substitution, relative with unknown directory) matches no `allow` pattern: text `.claude/tmp/../../x` or
/// `C:/x/$D` under `rm -rf .claude/tmp/*` / `rm -rf C:/x/*` could mean anything.
fn delete_targets(c: &SimpleCommand, cwd: Option<&str>) -> Option<Vec<(String, bool)>> {
    let base = c.base_name();
    let (head, targets) = match (c.shell, base.as_str()) {
        (Shell::Bash, "rm" | "rmdir") => posix_rm(&base, &c.args),
        (Shell::PowerShell, "remove-item" | "ri" | "rm" | "del" | "erase" | "rd" | "rmdir") => remove_item(&c.args),
        (Shell::Cmd, "rd" | "rmdir" | "del" | "erase") => cmd_del(&base, &c.args),
        _ => return None,
    };
    if targets.is_empty() {
        return Some(vec![(head, true)]);
    }
    Some(
        targets
            .iter()
            .map(|t| match full_path(t, cwd) {
                Some(p) => (format!("{head} {p}"), true),
                None => (format!("{head} {}", word_text(t, false)), false),
            })
            .collect(),
    )
}

/// Full path of a deletion target for matching (a glob stays a hole). `None`: cannot resolve.
fn full_path(w: &Word, cwd: Option<&str>) -> Option<String> {
    let lit = w.literal()?;
    let full = if paths::is_absolute(&lit) {
        lit
    } else if paths::is_drive_relative(&lit) || lit.starts_with('~') {
        return None;
    } else {
        format!("{}/{lit}", cwd?)
    };
    let mut p = paths::clean(&msys_to_windows(&full.replace('\\', "/")));
    if p.as_bytes().get(1) == Some(&b':') {
        p = p[..1].to_uppercase() + &p[1..];
    }
    Some(word_text(&Word { raw: w.raw.clone(), pieces: vec![Piece::Lit(p)], glob: w.glob }, false))
}

/// `/c/x` → `C:/x` (Git Bash on Windows).
fn msys_to_windows(p: &str) -> String {
    let b = p.as_bytes();
    if cfg!(windows) && b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        return format!("{}:{}", (b[1] as char).to_ascii_uppercase(), if b.len() == 2 { "/" } else { &p[2..] });
    }
    p.to_string()
}

fn posix_rm(base: &str, args: &[Word]) -> (String, Vec<Word>) {
    let mut short: Vec<char> = Vec::new();
    let mut long: Vec<String> = Vec::new();
    let mut targets = Vec::new();
    let mut opts = true;
    for w in args {
        match w.literal() {
            Some(s) if opts && s == "--" => opts = false,
            Some(s) if opts && s.starts_with("--") => match s.as_str() {
                "--recursive" => short.push('r'),
                "--force" => short.push('f'),
                "--dir" => short.push('d'),
                "--verbose" => short.push('v'),
                _ if s.starts_with("--interactive") => short.push('i'),
                _ => long.push(s),
            },
            Some(s) if opts && s.starts_with('-') && s.len() > 1 => short.extend(s[1..].chars().map(|c| if c == 'R' { 'r' } else { c })),
            _ => targets.push(w.clone()),
        }
    }
    short.sort_by_key(|c| match c {
        'r' => (0, *c),
        'f' => (1, *c),
        _ => (2, *c),
    });
    short.dedup();
    long.sort();
    long.dedup();
    let mut head = base.to_string();
    if !short.is_empty() {
        head.push_str(" -");
        head.extend(short);
    }
    for l in long {
        head.push(' ');
        head.push_str(&l);
    }
    (head, targets)
}

fn remove_item(args: &[Word]) -> (String, Vec<Word>) {
    const VALUE: &[&str] = &["filter", "include", "exclude", "erroraction", "ea", "warningaction", "wa", "informationaction", "infa", "errorvariable", "ev", "warningvariable", "wv", "informationvariable", "iv", "outvariable", "ov", "outbuffer", "ob", "pipelinevariable", "pv", "credential", "stream", "progressaction", "proga"];
    let (mut recurse, mut force) = (false, false);
    let mut targets = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let w = &args[i];
        i += 1;
        let Some(s) = w.literal() else {
            targets.push(w.clone());
            continue;
        };
        let Some(p) = s.strip_prefix('-').filter(|p| !p.is_empty()) else {
            targets.push(w.clone());
            continue;
        };
        let (p, inline) = match p.split_once(':') {
            Some((name, v)) => (name.to_lowercase(), !v.is_empty()),
            None => (p.to_lowercase(), false),
        };
        let prefix = |full: &str, min: usize| p.len() >= min && full.starts_with(p.as_str());
        if prefix("recurse", 1) {
            recurse = true;
        } else if prefix("force", 2) {
            force = true;
        } else if prefix("path", 1) || prefix("literalpath", 1) || p == "lp" || p == "pspath" {
            if !inline && let Some(t) = args.get(i) {
                targets.push(t.clone());
                i += 1;
            }
        } else if !inline && VALUE.iter().any(|v| *v == p || (p.len() >= 3 && v.starts_with(p.as_str()))) {
            i += 1;
        }
        // Other options (`-WhatIf`, `-Confirm`, `-Verbose`) only narrow the action: dropped.
    }
    let mut head = "Remove-Item".to_string();
    if recurse {
        head.push_str(" -Recurse");
    }
    if force {
        head.push_str(" -Force");
    }
    (head, targets)
}

fn cmd_del(base: &str, args: &[Word]) -> (String, Vec<Word>) {
    let mut flags: Vec<String> = Vec::new();
    let mut targets = Vec::new();
    for w in args {
        match w.literal() {
            Some(s) if s.starts_with('/') && s.len() == 2 => flags.push(s.to_lowercase()),
            _ => targets.push(w.clone()),
        }
    }
    flags.sort();
    flags.dedup();
    (join(base, &flags), targets)
}
