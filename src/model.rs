//! Command model: a flat list of parts that rules are applied to.
//! Decisions are in docs/design/command-model.md.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    PowerShell,
    Cmd,
}

/// Word piece.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// Literal: quotes removed, escapes expanded, known variables substituted.
    Lit(String),
    /// Variable with no known value: `HOME`, `env:temp`, `~`, `_`.
    Var(String),
    /// Substitution or expression: source text.
    Subst(String),
    /// Variable whose value was assigned by another operation of the chain. For matching it is a variable (operation
    /// isolation, docs/design/rules.md); the value is only for finding the script file and the command name.
    Assigned { name: String, value: Vec<Piece> },
}

impl Piece {
    fn push_resolved(&self, out: &mut Vec<Piece>) {
        match self {
            Piece::Assigned { value, .. } => value.iter().for_each(|p| p.push_resolved(out)),
            p => match (p, out.last_mut()) {
                (Piece::Lit(s), Some(Piece::Lit(last))) => last.push_str(s),
                _ => out.push(p.clone()),
            },
        }
    }
}

/// Command word: name, argument, value.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Word {
    /// Source text.
    pub raw: String,
    pub pieces: Vec<Piece>,
    /// Has a glob (`*`, `?`, `[`) outside quotes; in PowerShell, in any literal.
    pub glob: bool,
}

impl Word {
    pub fn lit(text: &str) -> Self {
        Word { raw: text.to_string(), pieces: vec![Piece::Lit(text.to_string())], glob: false }
    }

    /// Value, if the word is entirely literal.
    pub fn literal(&self) -> Option<String> {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Lit(s) => out.push_str(s),
                _ => return None,
            }
        }
        Some(out)
    }

    /// Word with assigned values expanded: for finding the script file and the command name, not for matching.
    pub fn resolved(&self) -> Word {
        let mut pieces = Vec::new();
        for p in &self.pieces {
            p.push_resolved(&mut pieces);
        }
        Word { raw: self.raw.clone(), pieces, glob: self.glob }
    }

    /// Text for parsing by a nested shell: literals as is, unknown and assigned variables as `${name}`,
    /// substitutions as source text.
    pub fn nested_source(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Lit(s) => out.push_str(s),
                Piece::Var(name) if name == "~" => out.push('~'),
                Piece::Var(name) | Piece::Assigned { name, .. } => {
                    out.push_str("${");
                    out.push_str(name);
                    out.push('}');
                }
                Piece::Subst(raw) => out.push_str(raw),
            }
        }
        out
    }

    /// For display and comparison: literals as is, the rest as `$name` / source text.
    pub fn display(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Lit(s) => out.push_str(s),
                Piece::Var(name) if name == "~" => out.push('~'),
                Piece::Var(name) | Piece::Assigned { name, .. } => {
                    out.push('$');
                    out.push_str(name);
                }
                Piece::Subst(raw) => out.push_str(raw),
            }
        }
        out
    }

    /// Base command name: for a literal, from the whole name; otherwise from the literal tail after the last
    /// path separator (`"$env:LOCALAPPDATA\...\tool.cmd"` → `tool`). Assigned values are expanded:
    /// `$O = "...\tool.cmd"; & $O`. `None` — name unknown.
    pub fn command_base(&self) -> Option<String> {
        let resolved = self.resolved();
        if let Some(lit) = resolved.literal() {
            return Some(base_name(&lit));
        }
        match resolved.pieces.last() {
            Some(Piece::Lit(tail)) => {
                let file = tail.rsplit_once(['/', '\\'])?.1;
                (!file.is_empty() && !self.glob).then(|| base_name(file))
            }
            _ => None,
        }
    }

    pub(crate) fn push_all(&mut self, pieces: impl IntoIterator<Item = Piece>) {
        for p in pieces {
            self.push(p);
        }
    }

    pub(crate) fn push(&mut self, piece: Piece) {
        if let (Piece::Lit(new), Some(Piece::Lit(last))) = (&piece, self.pieces.last_mut()) {
            last.push_str(new);
            return;
        }
        if piece == Piece::Lit(String::new()) {
            return;
        }
        self.pieces.push(piece);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// Operator as written: `>`, `>>`, `2>&1`, `<`, `<<`, `<<<`, `*>`.
    pub op: String,
    pub target: Option<Word>,
}

/// Where the command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cwd {
    /// One of the candidates; paths use `/`, without `.` and `..`.
    Known(Vec<String>),
    Unknown,
}

/// The wrapper itself, without the command it runs: `docker run --rm img`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub name: Word,
    pub args: Vec<Word>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleCommand {
    pub shell: Shell,
    pub name: Word,
    pub args: Vec<Word>,
    /// `FOO=1 cmd`, `env FOO=1 cmd`.
    pub env: Vec<(String, Word)>,
    pub redirects: Vec<Redirect>,
    pub cwd: Cwd,
    /// Has `--help`, `-?`, `/?`: arguments are data.
    pub help: bool,
    /// Runs in a container or on another machine.
    pub remote: bool,
    /// Arguments come from stdin (`xargs`).
    pub stdin_args: bool,
    /// Wrappers from `wrappers.toml` around this command, the outermost first.
    pub wrappers: Vec<Head>,
    /// This command is such a wrapper: without the command it runs.
    pub head: Option<Head>,
    /// Byte range in the source text of its own level (nested string, script).
    pub span: Range<usize>,
}

impl SimpleCommand {
    /// Name without path and `.exe`/`.cmd`/`.bat`/`.com` extension, lowercase (see `Word::command_base`).
    pub fn base_name(&self) -> String {
        self.name.command_base().unwrap_or_default()
    }

    /// Literal argument values; non-literal ones via `display()`.
    pub fn argv(&self) -> Vec<String> {
        self.args.iter().map(|w| w.literal().unwrap_or_else(|| w.display())).collect()
    }
}

pub fn base_name(name: &str) -> String {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name).to_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = file.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    file
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartKind {
    Command(SimpleCommand),
    /// Command is built on the fly.
    Dynamic { reason: String },
    /// Did not parse.
    Unparsed { reason: String },
    /// Running a script file that cannot be read. `remote` — file in a container or on another machine.
    /// `launcher` — the command that runs it.
    ScriptUnreadable { path: String, reason: String, remote: bool, launcher: Box<SimpleCommand> },
    /// A wrapper has a flag that is not in `wrappers.toml`: where the inner command starts is unknown.
    UnknownFlag { wrapper: String, flag: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Top,
    /// From a nested string or from under a wrapper: `bash -c`, `sudo`, `docker exec`.
    Nested { via: String },
    /// From a script file.
    Script { file: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub kind: PartKind,
    /// Index into `Analysis::segments`.
    pub segment: usize,
    pub origin: Origin,
}

/// Top-level command: between `;`, newline, `&&`, `||`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub span: Range<usize>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Analysis {
    pub parts: Vec<Part>,
    pub segments: Vec<Segment>,
}

impl Analysis {
    pub fn commands(&self) -> impl Iterator<Item = &SimpleCommand> {
        self.parts.iter().filter_map(|p| match &p.kind {
            PartKind::Command(c) => Some(c),
            _ => None,
        })
    }
}
