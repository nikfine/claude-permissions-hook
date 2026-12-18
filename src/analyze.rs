//! Shared parsing core: state (directory, variables), simple command, wrappers, nested shells, scripts.
//! Tree walking is in `bash.rs`, `powershell.rs`, `cmd.rs`.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use crate::fs::{Fs, Read};
use crate::model::*;
use crate::paths;
use crate::wrappers::{self, Split};

pub const MAX_DEPTH: usize = 8;
const MAX_CWD: usize = 8;

/// Parse a Bash or PowerShell tool command.
pub fn analyze(shell: Shell, command: &str, cwd: &str, fs: &dyn Fs) -> Analysis {
    let mut analysis = Analysis::default();
    let mut tainted = HashSet::new();
    let mut ctx = Ctx {
        fs,
        analysis: &mut analysis,
        tainted: &mut tainted,
        origin: Origin::Top,
        depth: 0,
        segment: None,
        remote: false,
        stdin_args: false,
        wrappers: Vec::new(),
    };
    let env = Env::new(cwd);
    run(&mut ctx, shell, env, command);
    if analysis.segments.is_empty() {
        analysis.segments.push(Segment { span: 0..command.len(), text: command.to_string() });
    }
    analysis
}

pub(crate) fn run(ctx: &mut Ctx, shell: Shell, env: Env, src: &str) -> Outcome {
    match shell {
        Shell::Bash => crate::bash::run(ctx, env, src),
        Shell::PowerShell => crate::powershell::run(ctx, env, src),
        Shell::Cmd => crate::cmd::run(ctx, env, src),
    }
}

// --- state -------------------------------------------------------------------------------------

pub type Vars = HashMap<String, Option<Vec<Piece>>>;

/// Copied at every tree node: the variable table is shared, copied only on write.
#[derive(Clone, Debug, PartialEq)]
pub struct Env {
    pub cwd: Cwd,
    /// Name → value in pieces (literals, environment variables, substitutions); `None` — assigned, but value
    /// unknown (branch, loop, `read`). No key — never assigned.
    pub vars: Rc<Vars>,
    /// `set -e`, `$ErrorActionPreference = 'Stop'`: stop after a failure.
    pub errexit: bool,
}

impl Env {
    pub fn new(cwd: &str) -> Self {
        let cwd = if cwd.is_empty() || !paths::is_absolute(cwd) { Cwd::Unknown } else { Cwd::Known(vec![paths::clean(cwd)]) };
        Env { cwd, vars: Rc::default(), errexit: false }
    }

    pub fn set(&mut self, name: &str, value: Option<Vec<Piece>>) {
        if self.vars.get(name) != Some(&value) {
            Rc::make_mut(&mut self.vars).insert(name.to_string(), value);
        }
    }

    pub fn union(a: &Env, b: &Env) -> Env {
        if Rc::ptr_eq(&a.vars, &b.vars) && a.cwd == b.cwd {
            return Env { errexit: a.errexit && b.errexit, ..a.clone() };
        }
        let cwd = match (&a.cwd, &b.cwd) {
            (Cwd::Known(x), Cwd::Known(y)) => {
                let mut all = x.clone();
                for p in y {
                    if !all.contains(p) {
                        all.push(p.clone());
                    }
                }
                if all.len() > MAX_CWD { Cwd::Unknown } else { Cwd::Known(all) }
            }
            _ => Cwd::Unknown,
        };
        let vars = if Rc::ptr_eq(&a.vars, &b.vars) || a.vars == b.vars {
            a.vars.clone()
        } else {
            let mut vars = Vars::new();
            for key in a.vars.keys().chain(b.vars.keys()) {
                let value = match (a.vars.get(key), b.vars.get(key)) {
                    (Some(x), Some(y)) if x == y => x.clone(),
                    _ => None,
                };
                vars.insert(key.clone(), value);
            }
            Rc::new(vars)
        };
        Env { cwd, vars, errexit: a.errexit && b.errexit }
    }

    /// After `eval $x` and the like: nothing is known.
    pub fn poison(&mut self) {
        self.cwd = Cwd::Unknown;
        for v in Rc::make_mut(&mut self.vars).values_mut() {
            *v = None;
        }
    }

    pub fn var(&self, name: &str) -> Option<&Vec<Piece>> {
        self.vars.get(name).and_then(|v| v.as_ref())
    }

    /// Variable value, if it is entirely literal.
    pub fn literal(&self, name: &str) -> Option<String> {
        let pieces = self.var(name)?;
        Word { raw: String::new(), pieces: pieces.clone(), glob: false }.literal()
    }
}

pub fn join(a: Option<Env>, b: Option<Env>) -> Option<Env> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some(Env::union(&a, &b)),
    }
}

/// State after a command: on success and on failure. `None` — unreachable (`exit`).
#[derive(Clone, Debug)]
pub struct Outcome {
    pub ok: Option<Env>,
    pub fail: Option<Env>,
}

impl Outcome {
    pub fn same(env: Env) -> Self {
        Outcome { ok: Some(env.clone()), fail: Some(env) }
    }

    pub fn unreachable() -> Self {
        Outcome { ok: None, fail: None }
    }

    /// State for the next command after `;` or a newline.
    pub fn next(&self) -> Option<Env> {
        let errexit = self.ok.as_ref().or(self.fail.as_ref()).is_some_and(|e| e.errexit);
        if errexit { self.ok.clone() } else { join(self.ok.clone(), self.fail.clone()) }
    }

    pub fn any(&self) -> Option<Env> {
        join(self.ok.clone(), self.fail.clone())
    }

    pub fn swap(self) -> Self {
        Outcome { ok: self.fail, fail: self.ok }
    }
}

/// Sequence: `next` of the previous one, or the same state if it is unreachable (parse anyway).
pub fn sequence<T>(items: impl IntoIterator<Item = T>, env: Env, mut step: impl FnMut(T, Env) -> Outcome) -> Outcome {
    let mut cur = env.clone();
    let mut last = Outcome::same(env);
    for item in items {
        last = step(item, cur.clone());
        cur = last.next().unwrap_or(cur);
    }
    last
}

/// Body that runs zero or more times (loop, block, branch without else).
pub fn maybe(env: &Env, body: Outcome) -> Outcome {
    let after = join(Some(env.clone()), body.any()).unwrap_or_else(|| env.clone());
    Outcome::same(after)
}

// --- context -----------------------------------------------------------------------------------

pub struct Ctx<'a> {
    pub fs: &'a dyn Fs,
    pub analysis: &'a mut Analysis,
    /// Names assigned in function bodies: not substituted.
    pub tainted: &'a mut HashSet<String>,
    pub origin: Origin,
    pub depth: usize,
    /// `None` — top level: segment by position.
    pub segment: Option<usize>,
    pub remote: bool,
    pub stdin_args: bool,
    /// See `SimpleCommand::wrappers`.
    pub wrappers: Vec<Head>,
}

impl Ctx<'_> {
    pub fn is_top(&self) -> bool {
        self.segment.is_none()
    }

    pub fn segment_at(&self, offset: usize) -> usize {
        if let Some(s) = self.segment {
            return s;
        }
        let segs = &self.analysis.segments;
        segs.iter().rposition(|s| s.span.start <= offset).unwrap_or(0)
    }

    pub fn push(&mut self, kind: PartKind, span: Range<usize>) {
        let segment = self.segment_at(span.start);
        self.analysis.parts.push(Part { kind, segment, origin: self.origin.clone() });
    }

    pub fn unparsed(&mut self, span: Range<usize>, reason: impl Into<String>) {
        self.push(PartKind::Unparsed { reason: reason.into() }, span);
    }

    pub fn dynamic(&mut self, span: Range<usize>, reason: impl Into<String>) {
        self.push(PartKind::Dynamic { reason: reason.into() }, span);
    }

    pub fn child(&mut self, origin: Origin, span: &Range<usize>) -> Ctx<'_> {
        let segment = Some(self.segment_at(span.start));
        Ctx {
            fs: self.fs,
            analysis: &mut *self.analysis,
            tainted: &mut *self.tainted,
            origin,
            depth: self.depth + 1,
            segment,
            remote: self.remote,
            stdin_args: false,
            wrappers: self.wrappers.clone(),
        }
    }

    pub fn set_var(&self, env: &mut Env, name: &str, value: Option<Vec<Piece>>) {
        let value = if self.tainted.contains(name) { None } else { value };
        env.set(name, value);
    }
}

// --- simple command ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stdin {
    Inherit,
    /// From the previous pipeline stage; `Some` if that stage only reads one file.
    Pipe(Option<Piped>),
    /// Heredoc or here-string body.
    Text(String),
}

/// A file the previous pipeline stage outputs as is: `cat f`, `Get-Content f`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piped {
    pub path: Word,
    pub cwd: Cwd,
}

/// The stage before `|` added exactly these parts: if it is one command that only outputs one file, that file.
pub fn piped_file(parts: &[Part]) -> Option<Piped> {
    let [Part { kind: PartKind::Command(c), .. }] = parts else { return None };
    if c.help || !c.redirects.is_empty() || c.args.iter().any(|w| w.glob) {
        return None;
    }
    let base = c.base_name();
    let path = match (c.shell, base.as_str()) {
        (Shell::Bash, "cat") => match c.args.as_slice() {
            [p] if !p.literal().is_some_and(|s| s.starts_with('-')) => p.clone(),
            _ => return None,
        },
        (Shell::PowerShell, "get-content" | "gc" | "cat" | "type") => {
            let mut path = None;
            let mut i = 0;
            while i < c.args.len() {
                let w = &c.args[i];
                let opt = w.literal().and_then(|s| s.strip_prefix('-').map(|p| p.trim_end_matches(':').to_lowercase()));
                match opt.as_deref() {
                    Some("raw") => i += 1,
                    Some("encoding" | "path" | "literalpath" | "lp") if i + 1 < c.args.len() => {
                        if opt.as_deref() != Some("encoding") {
                            if path.is_some() {
                                return None;
                            }
                            path = Some(c.args[i + 1].clone());
                        }
                        i += 2;
                    }
                    Some(_) => return None,
                    None if path.is_none() => {
                        path = Some(w.clone());
                        i += 1;
                    }
                    None => return None,
                }
            }
            path?
        }
        _ => return None,
    };
    Some(Piped { path, cwd: c.cwd.clone() })
}

pub struct RawCommand {
    pub shell: Shell,
    pub name: Word,
    pub args: Vec<Word>,
    pub env: Vec<(String, Word)>,
    pub redirects: Vec<Redirect>,
    pub stdin: Stdin,
    pub span: Range<usize>,
    /// PowerShell: `. script` (dot-source).
    pub dot: bool,
}

const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "ash"];

fn lits(args: &[Word]) -> Vec<Option<String>> {
    args.iter().map(Word::literal).collect()
}

fn is_help(shell: Shell, base: &str, args: &[Word]) -> bool {
    let a = lits(args);
    let any = |f: &dyn Fn(&str) -> bool| a.iter().flatten().any(|s| f(s));
    if any(&|s| s == "--help" || s == "/?" || s == "-?") {
        return true;
    }
    if shell == Shell::PowerShell && any(&|s| s.eq_ignore_ascii_case("-help")) {
        return true;
    }
    base == "git" && (a.first().and_then(|s| s.as_deref()) == Some("help") || any(&|s| s == "-h"))
}

fn simple(ctx: &Ctx, cwd: &Cwd, raw: &RawCommand, help: bool) -> SimpleCommand {
    SimpleCommand {
        shell: raw.shell,
        name: raw.name.clone(),
        args: raw.args.clone(),
        env: raw.env.clone(),
        redirects: raw.redirects.clone(),
        cwd: cwd.clone(),
        help,
        remote: ctx.remote,
        stdin_args: ctx.stdin_args,
        wrappers: ctx.wrappers.clone(),
        head: None,
        span: raw.span.clone(),
    }
}

/// Process a simple command: add a part, strip wrappers, parse nested code, track `cd`.
pub fn emit(ctx: &mut Ctx, mut env: Env, raw: RawCommand) -> Outcome {
    if ctx.depth > MAX_DEPTH {
        ctx.unparsed(raw.span.clone(), "nesting deeper than 8");
        return Outcome::same(env);
    }
    let Some(base) = raw.name.command_base() else {
        ctx.dynamic(raw.span.clone(), format!("command name is built at runtime: {}", raw.name.raw));
        return Outcome::same(env);
    };
    let resolved_name = raw.name.resolved();
    let name = resolved_name.literal().unwrap_or_else(|| resolved_name.display());
    let help = is_help(raw.shell, &base, &raw.args);
    let split = wrappers::split(&base, &raw.args);
    let head = match &split {
        Split::Inner { at, .. } => Some(Head { name: raw.name.clone(), args: raw.args[..*at].to_vec() }),
        _ => None,
    };
    let part = SimpleCommand { head: head.clone(), ..simple(ctx, &env.cwd, &raw, help) };
    ctx.push(PartKind::Command(part), raw.span.clone());
    if help {
        return Outcome::same(env);
    }
    let ps = raw.shell == Shell::PowerShell;
    let a = lits(&raw.args);

    // Flow and state control.
    match base.as_str() {
        "exit" | "return" | "logout" | "throw" => return Outcome::unreachable(),
        "cd" | "chdir" | "pushd" | "set-location" | "sl" | "push-location" => return stop_on_error(&raw, change_dir(ctx, env, &raw)),
        "popd" | "pop-location" => {
            env.cwd = Cwd::Unknown;
            return Outcome::same(env);
        }
        "set" if raw.shell == Shell::Bash => {
            set_options(&mut env, &a);
            return Outcome::same(env);
        }
        "read" | "mapfile" | "readarray" | "getopts" | "unset" if raw.shell == Shell::Bash => {
            for name in a.iter().flatten().filter(|s| is_ident(s)) {
                ctx.set_var(&mut env, name, None);
            }
            return Outcome::same(env);
        }
        "set-variable" | "new-variable" | "remove-variable" | "clear-variable" | "sv" | "nv" | "rv" | "clv" if ps => {
            for name in a.iter().flatten().filter(|s| is_ident(s)) {
                ctx.set_var(&mut env, &name.to_lowercase(), None);
            }
            return Outcome::same(env);
        }
        _ => {}
    }

    let mut outcome = match base.as_str() {
        b if SHELLS.contains(&b) => {
            nested_shell(ctx, &env, &raw);
            Outcome::same(env.clone())
        }
        "powershell" | "pwsh" => {
            nested_powershell(ctx, &env, &raw, &base);
            Outcome::same(env.clone())
        }
        "cmd" => {
            nested_cmd(ctx, &env, &raw);
            Outcome::same(env.clone())
        }
        "eval" if raw.shell == Shell::Bash => eval(ctx, env.clone(), &raw, Shell::Bash, &raw.args),
        "invoke-expression" | "iex" if ps => {
            let args = param_value(&raw.args, &["command"]).map(|w| vec![w]).unwrap_or_else(|| raw.args.clone());
            match (&raw.stdin, args.is_empty()) {
                // Code from the pipeline: a file read by the previous stage is parsed, anything else is not known.
                (Stdin::Pipe(Some(p)), true) => piped_script(ctx, &env, &raw, p, Shell::PowerShell, ScriptMode::Shared),
                (Stdin::Pipe(None), true) => {
                    ctx.dynamic(raw.span.clone(), "Invoke-Expression reads code from a pipe");
                    let mut env = env.clone();
                    env.poison();
                    Outcome::same(env)
                }
                _ => eval(ctx, env.clone(), &raw, Shell::PowerShell, &args),
            }
        }
        "source" | "." if raw.shell == Shell::Bash => match raw.args.first() {
            Some(path) => script(ctx, env.clone(), &raw, path, Shell::Bash, ScriptMode::Shared),
            None => Outcome::same(env.clone()),
        },
        "start-process" | "saps" | "start" if ps => {
            start_process(ctx, &env, &raw);
            Outcome::same(env.clone())
        }
        "find" => {
            find(ctx, &env, &raw);
            Outcome::same(env.clone())
        }
        _ => match split {
            Split::Inner { wrapper, argv, .. } => {
                let inner = Unwrapped { via: wrapper, inner: Inner::Argv(argv), env: Vec::new(), remote: true, stdin_args: false };
                wrapped(ctx, env.clone(), &raw, inner, head)
            }
            Split::UnknownFlag { wrapper, flag } => {
                ctx.push(PartKind::UnknownFlag { wrapper, flag }, raw.span.clone());
                Outcome::same(env.clone())
            }
            Split::None => match unwrap(&base, &raw.args, ps) {
                Some(inner) => wrapped(ctx, env.clone(), &raw, inner, None),
                None => Outcome::same(env.clone()),
            },
        },
    };

    // Running a script file by name. Without a path the shell searches PATH, not the directory: those are not read.
    let has_path = name.contains('/') || name.contains('\\');
    if has_path && !SHELLS.contains(&base.as_str()) && base != "source" && base != "." {
        let lower = name.to_lowercase();
        if ps && lower.ends_with(".ps1") {
            let mode = if raw.dot { ScriptMode::Shared } else { ScriptMode::Location };
            outcome = script(ctx, env.clone(), &raw, &raw.name, Shell::PowerShell, mode);
        } else if raw.shell == Shell::Bash && lower.ends_with(".sh") {
            script(ctx, env.clone(), &raw, &raw.name, Shell::Bash, ScriptMode::Child);
        } else if raw.shell == Shell::Bash {
            shebang_script(ctx, &env, &raw, &name);
        }
    }

    stop_on_error(&raw, outcome)
}

/// PowerShell: `-ErrorAction Stop` makes the error terminating: stop after a failure.
fn stop_on_error(raw: &RawCommand, mut outcome: Outcome) -> Outcome {
    if raw.shell == Shell::PowerShell
        && param_value(&raw.args, &["erroraction", "ea"]).and_then(|w| w.literal()).is_some_and(|v| v.eq_ignore_ascii_case("stop"))
    {
        outcome.fail = None;
    }
    outcome
}

pub fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn set_options(env: &mut Env, a: &[Option<String>]) {
    let mut i = 0;
    while i < a.len() {
        let Some(s) = a[i].as_deref() else {
            i += 1;
            continue;
        };
        if s == "-o" || s == "+o" {
            if a.get(i + 1).and_then(|x| x.as_deref()) == Some("errexit") {
                env.errexit = s == "-o";
            }
            i += 2;
            continue;
        }
        if let Some(flags) = s.strip_prefix('-') {
            if flags.contains('e') && !flags.starts_with('-') {
                env.errexit = true;
            }
        } else if let Some(flags) = s.strip_prefix('+')
            && flags.contains('e')
        {
            env.errexit = false;
        }
        i += 1;
    }
}

/// Value of a named PowerShell parameter (`-Name value`, a name prefix of at least 2 characters is allowed).
pub fn param_value(args: &[Word], names: &[&str]) -> Option<Word> {
    let mut i = 0;
    while i < args.len() {
        if let Some(s) = args[i].literal()
            && let Some(p) = s.strip_prefix('-')
        {
            let p = p.trim_end_matches(':').to_lowercase();
            if !p.is_empty() && names.iter().any(|n| *n == p || (p.len() >= 2 && n.starts_with(&p))) {
                return args.get(i + 1).cloned();
            }
        }
        i += 1;
    }
    None
}

// --- directory ---------------------------------------------------------------------------------

fn change_dir(ctx: &mut Ctx, env: Env, raw: &RawCommand) -> Outcome {
    let ps = raw.shell == Shell::PowerShell;
    let mut target: Option<&Word> = None;
    let mut i = 0;
    while i < raw.args.len() {
        let w = &raw.args[i];
        match w.literal() {
            Some(s) if ps && s.starts_with('-') && s.len() > 1 => {
                let p = s[1..].trim_end_matches(':').to_lowercase();
                if p == "path" || p == "literalpath" || p == "lp" {
                    target = raw.args.get(i + 1);
                    break;
                }
                if p == "stackname" {
                    i += 1;
                }
            }
            Some(s) if raw.shell == Shell::Bash && s.starts_with('-') && s.len() > 1 && s != "-" => {
                if s == "--" {
                    target = raw.args.get(i + 1);
                    break;
                }
            }
            Some(s) if raw.shell == Shell::Cmd && s.eq_ignore_ascii_case("/d") => {}
            _ => {
                target = Some(w);
                break;
            }
        }
        i += 1;
    }
    let mut ok = env.clone();
    match target {
        None if ps || raw.shell == Shell::Cmd => return Outcome::same(env),
        None => ok.cwd = home(ctx).map(|h| Cwd::Known(vec![h])).unwrap_or(Cwd::Unknown),
        Some(t) => ok.cwd = resolve_dir(ctx, &env.cwd, t),
    }
    Outcome { ok: Some(ok), fail: Some(env) }
}

fn home(ctx: &Ctx) -> Option<String> {
    ctx.fs.home()
}

/// Directory after changing to `target` from `cwd`.
fn resolve_dir(ctx: &Ctx, cwd: &Cwd, target: &Word) -> Cwd {
    let target = &target.resolved();
    let Some(t) = target.literal().or_else(|| tilde(ctx, target)) else { return Cwd::Unknown };
    if t == "-" || t.is_empty() || paths::is_drive_relative(&t) || (t.contains(':') && !paths::is_absolute(&t)) {
        return Cwd::Unknown;
    }
    if paths::is_absolute(&t) {
        return Cwd::Known(vec![paths::clean(&t)]);
    }
    match cwd {
        Cwd::Known(list) => {
            let mut out: Vec<String> = Vec::new();
            for base in list {
                let p = paths::join(base, &t);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            Cwd::Known(out)
        }
        Cwd::Unknown => Cwd::Unknown,
    }
}

/// `~` and `~/x` when the home directory is known.
fn tilde(ctx: &Ctx, w: &Word) -> Option<String> {
    match w.pieces.as_slice() {
        [Piece::Var(v)] if v == "~" => home(ctx),
        [Piece::Var(v), Piece::Lit(rest)] if v == "~" => home(ctx).map(|h| format!("{h}{rest}")),
        _ => None,
    }
}

/// Path with process environment variables: `$env:USERPROFILE\x.ps1`, `$USERPROFILE/x.sh`.
fn expand_env(ctx: &Ctx, path: &Word) -> Option<String> {
    let mut out = String::new();
    for (i, piece) in path.pieces.iter().enumerate() {
        match piece {
            Piece::Lit(s) => out.push_str(s),
            Piece::Var(v) if v == "~" && i == 0 => out.push_str(&home(ctx)?),
            Piece::Var(v) => out.push_str(&ctx.fs.env(v.strip_prefix("env:").unwrap_or(v))?),
            Piece::Subst(_) | Piece::Assigned { .. } => return None,
        }
    }
    Some(out)
}

/// Paths of a file to read: one per directory candidate.
fn resolve_file(ctx: &Ctx, cwd: &Cwd, path: &Word) -> Result<Vec<String>, String> {
    let resolved = path.resolved();
    let Some(p) = resolved.literal().or_else(|| expand_env(ctx, &resolved)) else {
        return Err(format!("path is built at runtime: {}", path.raw));
    };
    if paths::is_absolute(&p) {
        return Ok(vec![paths::clean(&p)]);
    }
    match cwd {
        Cwd::Known(list) => Ok(list.iter().map(|b| paths::join(b, &p)).collect()),
        Cwd::Unknown => Err("relative path, working directory unknown".into()),
    }
}

// --- nested shells -----------------------------------------------------------------------------

fn nested(ctx: &mut Ctx, env: Env, raw: &RawCommand, shell: Shell, src: &str, via: &str) -> Outcome {
    let mut child = ctx.child(Origin::Nested { via: via.to_string() }, &raw.span);
    run(&mut child, shell, env, src)
}

/// Fresh child process state: same directory, no variables.
fn child_env(env: &Env) -> Env {
    Env { cwd: env.cwd.clone(), vars: Rc::default(), errexit: false }
}

fn nested_shell(ctx: &mut Ctx, env: &Env, raw: &RawCommand) {
    let a = lits(&raw.args);
    let mut c = false;
    let mut s = false;
    // `-n` / `-o noexec`: syntax check only, nothing runs (an interactive shell ignores it).
    let mut noexec = false;
    let mut interactive = false;
    let mut i = 0;
    while i < a.len() {
        let Some(x) = a[i].as_deref() else { break };
        if x == "--" || x == "-" {
            i += 1;
            break;
        }
        if x.starts_with("--") {
            i += if x == "--rcfile" || x == "--init-file" { 2 } else { 1 };
            continue;
        }
        if (x.starts_with('-') || x.starts_with('+')) && x.len() > 1 {
            let on = x.starts_with('-');
            let flags = &x[1..];
            if on && flags.contains('c') {
                c = true;
            }
            if flags.contains('s') {
                s = true;
            }
            if on && flags.contains('i') {
                interactive = true;
            }
            if flags.contains('n') {
                noexec = on;
            }
            if flags.contains('o') || flags.contains('O') {
                if flags.contains('o') && a.get(i + 1).and_then(|v| v.as_deref()) == Some("noexec") {
                    noexec = on;
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        break;
    }
    if noexec && !interactive {
        return;
    }
    let via = base_name(&raw.name.literal().unwrap_or_default());
    if c {
        match raw.args.get(i) {
            Some(cmd) => {
                nested(ctx, child_env(env), raw, Shell::Bash, &cmd.nested_source(), &format!("{via} -c"));
            }
            None => ctx.unparsed(raw.span.clone(), format!("{via} -c without a command string")),
        }
    } else if !s && i < raw.args.len() {
        script(ctx, env.clone(), raw, &raw.args[i], Shell::Bash, ScriptMode::Child);
    } else {
        stdin_script(ctx, env, raw, Shell::Bash, &via);
    }
}

/// Script from shell stdin: a heredoc is parsed, a pipeline on the fly.
fn stdin_script(ctx: &mut Ctx, env: &Env, raw: &RawCommand, shell: Shell, via: &str) {
    match &raw.stdin {
        Stdin::Text(text) => {
            nested(ctx, child_env(env), raw, shell, text, &format!("{via} <<"));
        }
        Stdin::Pipe(Some(p)) => {
            piped_script(ctx, env, raw, p, shell, ScriptMode::Child);
        }
        Stdin::Pipe(None) => ctx.dynamic(raw.span.clone(), format!("{via} reads its script from a pipe")),
        Stdin::Inherit => {}
    }
}

/// `cat f | sh`, `Get-Content f | iex`: the file is the script, read from the directory of the stage that output it.
fn piped_script(ctx: &mut Ctx, env: &Env, raw: &RawCommand, p: &Piped, shell: Shell, mode: ScriptMode) -> Outcome {
    let mut at = env.clone();
    at.cwd = p.cwd.clone();
    let o = script(ctx, at, raw, &p.path, shell, mode);
    match mode {
        // `| iex` runs in the caller's scope.
        ScriptMode::Shared => o,
        _ => Outcome::same(env.clone()),
    }
}

fn nested_powershell(ctx: &mut Ctx, env: &Env, raw: &RawCommand, base: &str) {
    let mut i = 0;
    while i < raw.args.len() {
        let Some(x) = raw.args[i].literal() else { break };
        let Some(p) = x.strip_prefix('-').or_else(|| x.strip_prefix('/')).filter(|p| !p.is_empty()) else { break };
        let p = p.trim_start_matches('-').to_lowercase();
        let is = |full: &str, min: usize| p.len() >= min && full.starts_with(p.as_str());
        if matches!(p.as_str(), "ex" | "ep") || is("executionpolicy", 3) {
            i += 2;
        } else if p == "c" || is("command", 2) {
            command_string(ctx, env, raw, &raw.args[i + 1..], base);
            return;
        } else if p == "f" || is("file", 2) {
            if let Some(path) = raw.args.get(i + 1) {
                script(ctx, env.clone(), raw, path, Shell::PowerShell, ScriptMode::Child);
            }
            return;
        } else if p == "e" || p == "ec" || is("encodedcommand", 2) {
            ctx.dynamic(raw.span.clone(), format!("{base} -EncodedCommand"));
            return;
        } else if p == "w" || is("windowstyle", 2) || p == "v" || is("version", 2) || is("configurationname", 3) || p == "o" || p == "of" || is("outputformat", 2) || p == "if" || is("inputformat", 2) || is("psconsolefile", 2) || p == "wd" || is("workingdirectory", 2) || p == "settingsfile" {
            i += 2;
        } else {
            i += 1;
        }
    }
    if i < raw.args.len() {
        if base == "pwsh" {
            script(ctx, env.clone(), raw, &raw.args[i], Shell::PowerShell, ScriptMode::Child);
        } else {
            command_string(ctx, env, raw, &raw.args[i..], base);
        }
    }
}

fn command_string(ctx: &mut Ctx, env: &Env, raw: &RawCommand, rest: &[Word], base: &str) {
    if rest.is_empty() {
        ctx.unparsed(raw.span.clone(), format!("{base} -Command without a command string"));
        return;
    }
    if rest.len() == 1 && rest[0].literal().as_deref() == Some("-") {
        stdin_script(ctx, env, raw, Shell::PowerShell, base);
        return;
    }
    let src: Vec<String> = rest.iter().map(Word::nested_source).collect();
    nested(ctx, child_env(env), raw, Shell::PowerShell, &src.join(" "), &format!("{base} -Command"));
}

fn nested_cmd(ctx: &mut Ctx, env: &Env, raw: &RawCommand) {
    let a = lits(&raw.args);
    for (i, x) in a.iter().enumerate() {
        let Some(x) = x.as_deref() else { return };
        let flag = x.trim_start_matches('/').to_lowercase();
        if x.starts_with('/') && (flag == "c" || flag == "k") {
            let rest: Vec<String> = raw.args[i + 1..].iter().map(Word::nested_source).collect();
            if rest.is_empty() {
                ctx.unparsed(raw.span.clone(), "cmd /c without a command string");
            } else {
                nested(ctx, child_env(env), raw, Shell::Cmd, &rest.join(" "), "cmd /c");
            }
            return;
        }
        if !x.starts_with('/') {
            return;
        }
    }
}

fn eval(ctx: &mut Ctx, mut env: Env, raw: &RawCommand, shell: Shell, args: &[Word]) -> Outcome {
    let via = if shell == Shell::Bash { "eval" } else { "Invoke-Expression" };
    let src: Option<Vec<String>> = args.iter().map(Word::literal).collect();
    match src {
        Some(parts) if !parts.is_empty() => nested(ctx, env, raw, shell, &parts.join(" "), via),
        Some(_) => Outcome::same(env),
        None => {
            ctx.dynamic(raw.span.clone(), format!("{via} with a substitution"));
            env.poison();
            Outcome::same(env)
        }
    }
}

fn start_process(ctx: &mut Ctx, env: &Env, raw: &RawCommand) {
    let positional: Vec<&Word> = {
        let mut out = Vec::new();
        let mut i = 0;
        while i < raw.args.len() {
            match raw.args[i].literal() {
                Some(s) if s.starts_with('-') && s.len() > 1 => {
                    let p = s[1..].trim_end_matches(':').to_lowercase();
                    let flag = matches!(p.as_str(), "wait" | "nonewwindow" | "passthru" | "usenewenvironment" | "loaduserprofile");
                    i += if flag { 1 } else { 2 };
                }
                _ => {
                    out.push(&raw.args[i]);
                    i += 1;
                }
            }
        }
        out
    };
    let file = param_value(&raw.args, &["filepath"]).or_else(|| positional.first().map(|w| (*w).clone()));
    let list = param_value(&raw.args, &["argumentlist"]).or_else(|| param_value(&raw.args, &["args"])).or_else(|| positional.get(1).map(|w| (*w).clone()));
    let Some(file) = file else { return };
    // A variable assigned earlier in the chain gives the name, as with `& $exe`; for matching it stays a variable.
    if file.resolved().literal().is_none() {
        ctx.dynamic(raw.span.clone(), format!("Start-Process {}", file.raw));
        return;
    }
    let args = match list {
        None => Vec::new(),
        Some(w) => match split_command_words(&w) {
            Some(args) => args,
            None => {
                ctx.dynamic(raw.span.clone(), format!("Start-Process with arguments {}", w.raw));
                return;
            }
        },
    };
    let inner = RawCommand {
        shell: Shell::PowerShell,
        name: file,
        args,
        env: Vec::new(),
        redirects: Vec::new(),
        stdin: Stdin::Inherit,
        span: raw.span.clone(),
        dot: false,
    };
    let mut child = ctx.child(Origin::Nested { via: "Start-Process".into() }, &raw.span);
    emit(&mut child, child_env(env), inner);
}

/// `-ArgumentList` value split like a Windows command line. Assigned variables stay pieces of their word (variables
/// for matching, values for finding a script); their value must be literal, and outside quotes it must not contain
/// whitespace or quotes. `None`: an unknown variable or a substitution.
fn split_command_words(w: &Word) -> Option<Vec<Word>> {
    let mut out: Vec<Word> = Vec::new();
    let mut cur: Vec<Piece> = Vec::new();
    let (mut quoted, mut any) = (false, false);
    let finish = |cur: &mut Vec<Piece>, out: &mut Vec<Word>| {
        let pieces = std::mem::take(cur);
        let raw = Word { raw: String::new(), pieces: pieces.clone(), glob: false }.display();
        out.push(Word { raw, pieces, glob: false });
    };
    for piece in &w.pieces {
        match piece {
            Piece::Lit(s) => {
                for c in s.chars() {
                    match c {
                        '"' => {
                            quoted = !quoted;
                            any = true;
                        }
                        c if c.is_whitespace() && !quoted => {
                            if any || !cur.is_empty() {
                                finish(&mut cur, &mut out);
                            }
                            any = false;
                        }
                        c => match cur.last_mut() {
                            Some(Piece::Lit(last)) => last.push(c),
                            _ => cur.push(Piece::Lit(c.to_string())),
                        },
                    }
                }
            }
            Piece::Assigned { .. } => {
                let value = Word { raw: String::new(), pieces: vec![piece.clone()], glob: false }.resolved().literal()?;
                if !quoted && value.chars().any(|c| c.is_whitespace() || c == '"') {
                    return None;
                }
                cur.push(piece.clone());
            }
            Piece::Var(_) | Piece::Subst(_) => return None,
        }
    }
    if any || !cur.is_empty() {
        finish(&mut cur, &mut out);
    }
    Some(out)
}

/// Windows command line: spaces split, `"..."` joins.
pub fn split_command_line(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

// --- wrappers ----------------------------------------------------------------------------------

pub struct Unwrapped {
    pub via: String,
    pub inner: Inner,
    pub env: Vec<(String, Word)>,
    pub remote: bool,
    pub stdin_args: bool,
}

pub enum Inner {
    Argv(Vec<Word>),
    /// String for a shell (ssh, wsl without `-e`).
    Shell(String),
}

/// `find`: `-exec`/`-execdir`/`-ok`/`-okdir … ;|+` — nested command, `-delete` — deletion of the search roots
/// (`rm -rf <root>`: what is found under the root is deleted; checked as deletion of that directory).
fn find(ctx: &mut Ctx, env: &Env, raw: &RawCommand) {
    let args = &raw.args;
    let mut i = 0;
    while let Some(s) = args.get(i).and_then(Word::literal) {
        match s.as_str() {
            "-H" | "-L" | "-P" => i += 1,
            "-D" => i += 2,
            s if s.starts_with("-O") => i += 1,
            _ => break,
        }
    }
    // Roots come before the first expression; no roots — current directory.
    let mut roots = Vec::new();
    while let Some(w) = args.get(i) {
        if w.literal().is_some_and(|s| s.starts_with('-') || matches!(s.as_str(), "(" | ")" | "!" | ",")) {
            break;
        }
        roots.push(w.clone());
        i += 1;
    }
    if roots.is_empty() {
        roots.push(Word::lit("."));
    }
    let part = |ctx: &mut Ctx, via: &str, cwd: Cwd, name: Word, args: Vec<Word>| {
        let mut child = ctx.child(Origin::Nested { via: via.to_string() }, &raw.span);
        let inner = RawCommand {
            shell: Shell::Bash,
            name,
            args,
            env: Vec::new(),
            redirects: Vec::new(),
            stdin: Stdin::Inherit,
            span: raw.span.clone(),
            dot: false,
        };
        let mut start = child_env(env);
        start.cwd = cwd;
        emit(&mut child, start, inner);
    };
    while i < args.len() {
        let op = args[i].literal().unwrap_or_default();
        match op.as_str() {
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let from = i + 1;
                let end = args[from..].iter().position(|w| matches!(w.literal().as_deref(), Some(";" | "+"))).map_or(args.len(), |p| from + p);
                let mut argv: Vec<Word> = args[from..end].iter().map(find_placeholder).collect();
                if !argv.is_empty() {
                    let name = argv.remove(0);
                    // -execdir runs in the found file's directory.
                    let cwd = if op.ends_with("dir") { Cwd::Unknown } else { env.cwd.clone() };
                    part(ctx, &format!("find {op}"), cwd, name, argv);
                }
                i = end + 1;
            }
            "-delete" => {
                let mut argv = vec![Word::lit("-rf")];
                argv.extend(roots.iter().cloned());
                part(ctx, "find -delete", env.cwd.clone(), Word::lit("rm"), argv);
                i += 1;
            }
            _ => i += 1,
        }
    }
}

/// `{}` in a `find -exec` command is the found file's path: value unknown.
fn find_placeholder(w: &Word) -> Word {
    if !w.pieces.iter().any(|p| matches!(p, Piece::Lit(s) if s.contains("{}"))) {
        return w.clone();
    }
    let mut out = Word { raw: w.raw.clone(), pieces: Vec::new(), glob: w.glob };
    for p in &w.pieces {
        match p {
            Piece::Lit(s) => {
                for (k, chunk) in s.split("{}").enumerate() {
                    if k > 0 {
                        out.pieces.push(Piece::Subst("{}".into()));
                    }
                    if !chunk.is_empty() {
                        out.pieces.push(Piece::Lit(chunk.to_string()));
                    }
                }
            }
            p => out.pieces.push(p.clone()),
        }
    }
    out
}

/// Index of the first positional argument: skip flags and the values of flags from `values`.
fn skip_opts(args: &[Word], values: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let Some(s) = args[i].literal() else { return Some(i) };
        if s == "--" {
            return Some(i + 1);
        }
        if !s.starts_with('-') || s.len() == 1 {
            return Some(i);
        }
        let name = s.split('=').next().unwrap_or(&s);
        i += if !s.contains('=') && values.contains(&name) { 2 } else { 1 };
    }
    None
}

fn rest(args: &[Word], from: Option<usize>) -> Option<Vec<Word>> {
    let from = from?;
    (from < args.len()).then(|| args[from..].to_vec())
}

/// Word in bash single quotes.
fn sh_quote(w: &Word) -> String {
    match w.literal() {
        Some(s) if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "-_./:=@%+,".contains(c)) => s,
        Some(s) => format!("'{}'", s.replace('\'', r"'\''")),
        None => w.nested_source(),
    }
}

fn unwrap(base: &str, args: &[Word], ps: bool) -> Option<Unwrapped> {
    let mk = |via: &str, argv: Vec<Word>| Unwrapped { via: via.into(), inner: Inner::Argv(argv), env: Vec::new(), remote: false, stdin_args: false };
    let a0 = args.first().and_then(Word::literal);
    match base {
        "sudo" | "doas" => rest(args, skip_opts(args, &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T", "--user", "--group"])).map(|v| mk(base, v)),
        "nohup" | "builtin" => rest(args, Some(0)).map(|v| mk(base, v)),
        "time" => rest(args, skip_opts(args, &["-f", "-o", "--format", "--output"])).map(|v| mk(base, v)),
        "nice" => rest(args, skip_opts(args, &["-n", "--adjustment"])).map(|v| mk(base, v)),
        "ionice" => rest(args, skip_opts(args, &["-c", "-n", "-p", "-P", "-u"])).map(|v| mk(base, v)),
        "exec" => rest(args, skip_opts(args, &["-a"])).map(|v| mk(base, v)),
        "command" => {
            if args.iter().filter_map(Word::literal).take_while(|s| s.starts_with('-')).any(|s| s.contains('v') || s.contains('V')) {
                return None; // command -v — lookup, not a run
            }
            rest(args, skip_opts(args, &[])).map(|v| mk(base, v))
        }
        "timeout" => {
            let at = skip_opts(args, &["-s", "-k", "--signal", "--kill-after"])?;
            rest(args, Some(at + 1)).map(|v| mk(base, v))
        }
        "env" if !ps => {
            let mut i = skip_opts(args, &["-u", "-C", "-S", "--unset", "--chdir", "--split-string"])?;
            let mut env = Vec::new();
            while let Some(w) = args.get(i) {
                let Some(s) = w.literal() else { break };
                match s.split_once('=') {
                    Some((k, v)) if is_ident(k) => env.push((k.to_string(), Word::lit(v))),
                    _ => break,
                }
                i += 1;
            }
            let mut u = rest(args, Some(i)).map(|v| mk(base, v))?;
            u.env = env;
            Some(u)
        }
        "xargs" => {
            let values = ["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a", "--delimiter", "--max-args", "--max-procs", "--arg-file", "--max-lines", "--eof"];
            let mut u = rest(args, skip_opts(args, &values)).map(|v| mk(base, v))?;
            u.stdin_args = true;
            Some(u)
        }
        "kubectl" | "oc" if a0.as_deref() == Some("exec") => {
            let at = args.iter().position(|w| w.literal().as_deref() == Some("--"))?;
            let mut u = rest(args, Some(at + 1)).map(|v| mk(base, v))?;
            u.via = format!("{base} exec");
            u.remote = true;
            Some(u)
        }
        "ssh" => {
            let values = ["-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m", "-O", "-o", "-p", "-Q", "-R", "-S", "-W", "-w", "-B"];
            let host = skip_opts(args, &values)?;
            let cmd = rest(args, Some(host + 1))?;
            let src: Vec<String> = cmd.iter().map(|w| w.literal().unwrap_or_else(|| w.nested_source())).collect();
            Some(Unwrapped { via: "ssh".into(), inner: Inner::Shell(src.join(" ")), env: Vec::new(), remote: true, stdin_args: false })
        }
        "wsl" => {
            let mut i = 0;
            while i < args.len() {
                let s = args[i].literal()?;
                match s.as_str() {
                    "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type" => i += 2,
                    "-e" | "--exec" => return rest(args, Some(i + 1)).map(|v| mk("wsl -e", v)),
                    "--" => {
                        i += 1;
                        break;
                    }
                    s if s.starts_with('-') => return None, // --list, --shutdown and other control
                    _ => break,
                }
            }
            let cmd = rest(args, Some(i))?;
            let src: Vec<String> = cmd.iter().map(sh_quote).collect();
            Some(Unwrapped { via: "wsl".into(), inner: Inner::Shell(src.join(" ")), env: Vec::new(), remote: false, stdin_args: false })
        }
        _ => None,
    }
}

fn wrapped(ctx: &mut Ctx, env: Env, raw: &RawCommand, u: Unwrapped, head: Option<Head>) -> Outcome {
    let mut child = ctx.child(Origin::Nested { via: u.via.clone() }, &raw.span);
    child.remote |= u.remote;
    child.wrappers.extend(head);
    child.stdin_args = u.stdin_args;
    let in_shell = matches!(u.via.as_str(), "command" | "builtin" | "exec");
    match u.inner {
        Inner::Argv(mut argv) => {
            let name = argv.remove(0);
            let mut e = raw.env.clone();
            e.extend(u.env);
            let inner = RawCommand {
                shell: if raw.shell == Shell::PowerShell && !u.remote && u.via != "wsl -e" { Shell::PowerShell } else { Shell::Bash },
                name,
                args: argv,
                env: e,
                redirects: raw.redirects.clone(),
                stdin: raw.stdin.clone(),
                span: raw.span.clone(),
                dot: false,
            };
            let start = if u.remote || u.via.starts_with("wsl") { child_env(&env) } else { env.clone() };
            let o = emit(&mut child, start, inner);
            if in_shell { o } else { Outcome::same(env) }
        }
        Inner::Shell(src) => {
            run(&mut child, Shell::Bash, child_env(&env), &src);
            Outcome::same(env)
        }
    }
}

// --- scripts -----------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScriptMode {
    /// Separate process: the caller's state does not change.
    Child,
    /// `source`, dot-source: shared state.
    Shared,
    /// PowerShell script: own variables, shared directory.
    Location,
}

fn unreadable(ctx: &mut Ctx, env: &Env, raw: &RawCommand, path: String, reason: String) {
    let launcher = Box::new(simple(ctx, &env.cwd, raw, false));
    let remote = ctx.remote;
    ctx.push(PartKind::ScriptUnreadable { path, reason, remote, launcher }, raw.span.clone());
}

fn script(ctx: &mut Ctx, env: Env, raw: &RawCommand, path: &Word, shell: Shell, mode: ScriptMode) -> Outcome {
    let shown = path.literal().unwrap_or_else(|| path.raw.clone());
    let files = match resolve_file(ctx, &env.cwd, path) {
        Ok(f) => f,
        Err(reason) => {
            unreadable(ctx, &env, raw, shown, reason);
            return Outcome::same(env);
        }
    };
    let mut out: Option<Outcome> = None;
    let mut reason = "file not found";
    for file in files {
        let text = match ctx.fs.read(&file) {
            Read::Ok(t) => t,
            Read::TooBig => {
                reason = "file larger than 1 MB";
                continue;
            }
            Read::Missing => continue,
        };
        let start = match mode {
            ScriptMode::Shared => env.clone(),
            _ => child_env(&env),
        };
        let mut child = ctx.child(Origin::Script { file: file.clone() }, &raw.span);
        let o = run(&mut child, shell, start, &text);
        let o = match mode {
            ScriptMode::Shared => o,
            ScriptMode::Child => Outcome::same(env.clone()),
            ScriptMode::Location => {
                let mut e = env.clone();
                e.cwd = o.any().map(|x| x.cwd).unwrap_or(Cwd::Unknown);
                Outcome::same(e)
            }
        };
        out = Some(match out {
            None => o,
            Some(prev) => Outcome { ok: join(prev.ok, o.ok), fail: join(prev.fail, o.fail) },
        });
    }
    match out {
        Some(o) => o,
        None => {
            let reason = if ctx.remote { "file is in a container or on another machine" } else { reason };
            unreadable(ctx, &env, raw, shown, reason.into());
            Outcome::same(env)
        }
    }
}

/// `./configure`: if the file exists and starts with `#!...sh`, parse it; otherwise it is just a program.
fn shebang_script(ctx: &mut Ctx, env: &Env, raw: &RawCommand, name: &str) {
    let Ok(files) = resolve_file(ctx, &env.cwd, &Word::lit(name)) else { return };
    for file in files {
        if let Read::Ok(text) = ctx.fs.read(&file) {
            let first = text.lines().next().unwrap_or("");
            if first.starts_with("#!") && SHELLS.iter().any(|s| first.contains(&format!("/{s}")) || first.ends_with(&format!(" {s}"))) {
                let mut child = ctx.child(Origin::Script { file: file.clone() }, &raw.span);
                run(&mut child, Shell::Bash, child_env(env), &text);
            }
        }
    }
}

// --- shared by tree walkers --------------------------------------------------------------------

/// ERROR/MISSING nodes: at most three per tree.
pub fn report_errors(ctx: &mut Ctx, root: tree_sitter::Node, src: &str) {
    let mut found = Vec::new();
    collect_errors(root, &mut found);
    for node in found.into_iter().take(3) {
        let pos = node.start_position();
        let what = if node.is_missing() { format!("missing {}", node.kind()) } else { "syntax error".to_string() };
        let mut from = node.start_byte().saturating_sub(20);
        while !src.is_char_boundary(from) {
            from -= 1;
        }
        let mut to = (node.end_byte().max(node.start_byte()) + 20).min(src.len());
        while !src.is_char_boundary(to) {
            to += 1;
        }
        let snippet = src[from..to].replace('\n', " ");
        ctx.unparsed(node.start_byte()..node.end_byte(), format!("{what} at {}:{}: …{snippet}…", pos.row + 1, pos.column + 1));
    }
}

fn collect_errors<'t>(node: tree_sitter::Node<'t>, out: &mut Vec<tree_sitter::Node<'t>>) {
    if node.is_error() || node.is_missing() {
        out.push(node);
        return;
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_errors(child, out);
    }
}

pub fn text<'s>(node: tree_sitter::Node, src: &'s str) -> &'s str {
    &src[node.start_byte()..node.end_byte()]
}

pub fn span(node: tree_sitter::Node) -> Range<usize> {
    node.start_byte()..node.end_byte()
}
