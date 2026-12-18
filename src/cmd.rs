//! Minimal parsing of a `cmd /c` string: there is no tree-sitter grammar for cmd.
//! Operators `&`, `&&`, `||`, `|`, quotes, `^`, `%VAR%`, redirections, `if ...` and `for ... do`.
//! Operator precedence is ignored: left to right.

use std::ops::Range;

use crate::analyze::{emit, Ctx, Env, Outcome, RawCommand, Stdin};
use crate::model::*;

#[derive(Debug)]
enum Tok {
    Word(Word, Range<usize>),
    Op(&'static str),
    Redir(String, Option<Word>),
}

pub fn run(ctx: &mut Ctx, env: Env, src: &str) -> Outcome {
    if ctx.is_top() {
        ctx.analysis.segments = vec![Segment { span: 0..src.len(), text: src.to_string() }];
    }
    let toks = tokenize(src, &env);
    // Split into commands by operators.
    let mut cmds: Vec<(Option<&'static str>, Vec<Tok>)> = vec![(None, Vec::new())];
    for tok in toks {
        match tok {
            Tok::Op("(") | Tok::Op(")") => {}
            Tok::Op(op) => cmds.push((Some(op), Vec::new())),
            t => cmds.last_mut().expect("one").1.push(t),
        }
    }
    let mut o = Outcome::same(env.clone());
    let mut prev_env = env;
    for (op, toks) in cmds {
        let (input, stdin) = match op {
            None => (Some(prev_env.clone()), Stdin::Inherit),
            Some("&&") => (o.ok.clone(), Stdin::Inherit),
            Some("||") => (o.fail.clone(), Stdin::Inherit),
            Some("|") => (o.next(), Stdin::Pipe(None)),
            _ => (o.next(), Stdin::Inherit),
        };
        let input = input.unwrap_or_else(|| prev_env.clone());
        prev_env = input.clone();
        let next = command(ctx, input.clone(), toks, stdin);
        o = match op {
            Some("&&") => Outcome { ok: next.ok, fail: crate::analyze::join(o.fail, next.fail) },
            Some("||") => Outcome { ok: crate::analyze::join(o.ok, next.ok), fail: next.fail },
            _ => next,
        };
    }
    o
}

fn command(ctx: &mut Ctx, env: Env, toks: Vec<Tok>, stdin: Stdin) -> Outcome {
    let mut words = Vec::new();
    let mut redirects = Vec::new();
    let mut span: Option<Range<usize>> = None;
    for t in toks {
        match t {
            Tok::Word(w, r) => {
                span = Some(match span {
                    None => r,
                    Some(s) => s.start..r.end,
                });
                words.push(w);
            }
            Tok::Redir(op, target) => redirects.push(Redirect { op, target }),
            Tok::Op(_) => {}
        }
    }
    let words = strip_heads(words);
    if words.is_empty() {
        return Outcome::same(env);
    }
    let mut words = words.into_iter();
    let mut name = words.next().expect("non-empty");
    if let Some(Piece::Lit(s)) = name.pieces.first_mut()
        && let Some(rest) = s.strip_prefix('@')
    {
        *s = rest.to_string();
    }
    let raw = RawCommand {
        shell: Shell::Cmd,
        name,
        args: words.collect(),
        env: Vec::new(),
        redirects,
        stdin,
        span: span.unwrap_or(0..0),
        dot: false,
    };
    emit(ctx, env, raw)
}

/// `if [/i] [not] condition command`, `for ... do command`: keep the command.
fn strip_heads(words: Vec<Word>) -> Vec<Word> {
    let lower = |w: &Word| w.literal().unwrap_or_default().to_lowercase();
    let first = words.first().map(lower).unwrap_or_default();
    if first == "for" {
        return match words.iter().position(|w| lower(w) == "do") {
            Some(i) => strip_heads(words[i + 1..].to_vec()),
            None => Vec::new(),
        };
    }
    if first != "if" {
        return words;
    }
    let mut i = 1;
    while i < words.len() && matches!(lower(&words[i]).as_str(), "/i" | "not") {
        i += 1;
    }
    let cond = words.get(i).map(lower).unwrap_or_default();
    i += match cond.as_str() {
        "exist" | "errorlevel" | "defined" | "cmdextversion" => 2,
        c if c.contains("==") => 1,
        _ => {
            let op = words.get(i + 1).map(lower).unwrap_or_default();
            if matches!(op.as_str(), "==" | "equ" | "neq" | "lss" | "leq" | "gtr" | "geq") { 3 } else { 1 }
        }
    };
    strip_heads(words.get(i..).map(<[Word]>::to_vec).unwrap_or_default())
}

fn tokenize(src: &str, env: &Env) -> Vec<Tok> {
    let chars: Vec<(usize, char)> = src.char_indices().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut cur: Option<(Word, usize)> = None;
    let mut quoted = false;

    let finish = |cur: &mut Option<(Word, usize)>, end: usize, out: &mut Vec<Tok>| {
        if let Some((w, start)) = cur.take() {
            out.push(Tok::Word(w, start..end));
        }
    };

    while i < chars.len() {
        let (at, c) = chars[i];
        let next = chars.get(i + 1).map(|x| x.1);
        if !quoted {
            match c {
                ' ' | '\t' | '\r' | '\n' | ',' | ';' => {
                    finish(&mut cur, at, &mut out);
                    i += 1;
                    continue;
                }
                '&' | '|' => {
                    finish(&mut cur, at, &mut out);
                    let double = next == Some(c);
                    out.push(Tok::Op(match (c, double) {
                        ('&', true) => "&&",
                        ('&', false) => "&",
                        ('|', true) => "||",
                        _ => "|",
                    }));
                    i += if double { 2 } else { 1 };
                    continue;
                }
                '(' | ')' if cur.is_none() => {
                    out.push(Tok::Op(if c == '(' { "(" } else { ")" }));
                    i += 1;
                    continue;
                }
                '>' | '<' => {
                    // `2>` — a descriptor stuck to the operator.
                    let mut op = String::new();
                    if let Some((w, _)) = &cur
                        && matches!(w.literal().as_deref(), Some("1" | "2"))
                    {
                        op = w.literal().unwrap_or_default();
                        cur = None;
                    }
                    finish(&mut cur, at, &mut out);
                    op.push(c);
                    i += 1;
                    if chars.get(i).map(|x| x.1) == Some(c) {
                        op.push(c);
                        i += 1;
                    }
                    if chars.get(i).map(|x| x.1) == Some('&') {
                        op.push('&');
                        i += 1;
                        while let Some((_, d)) = chars.get(i).filter(|x| x.1.is_ascii_digit()) {
                            op.push(*d);
                            i += 1;
                        }
                        out.push(Tok::Redir(op, None));
                        continue;
                    }
                    while chars.get(i).is_some_and(|x| x.1 == ' ' || x.1 == '\t') {
                        i += 1;
                    }
                    // The target is the next word.
                    let mut target: Option<(Word, usize)> = None;
                    let mut q = false;
                    while i < chars.len() {
                        let (a, d) = chars[i];
                        if !q && (d.is_whitespace() || "&|<>()".contains(d)) {
                            break;
                        }
                        let t = target.get_or_insert_with(|| (Word::default(), a));
                        t.0.raw.push(d);
                        if d == '"' {
                            q = !q;
                        } else {
                            t.0.push(Piece::Lit(d.to_string()));
                        }
                        i += 1;
                    }
                    out.push(Tok::Redir(op, target.map(|t| t.0)));
                    continue;
                }
                '^' => {
                    let w = cur.get_or_insert_with(|| (Word::default(), at));
                    w.0.raw.push(c);
                    if let Some(n) = next {
                        w.0.raw.push(n);
                        w.0.push(Piece::Lit(n.to_string()));
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let w = cur.get_or_insert_with(|| (Word::default(), at));
        w.0.raw.push(c);
        match c {
            '"' => quoted = !quoted,
            '%' => {
                // %NAME% — environment variable.
                let rest: String = chars[i + 1..].iter().map(|x| x.1).take_while(|&d| d != '%' && d != ' ' && d != '"').collect();
                let closed = chars.get(i + 1 + rest.chars().count()).map(|x| x.1) == Some('%');
                if closed && !rest.is_empty() {
                    w.0.raw.push_str(&rest);
                    w.0.raw.push('%');
                    let name = rest.to_lowercase();
                    match env.var(&format!("env:{name}")) {
                        Some(v) => w.0.push(Piece::Assigned { name: format!("env:{name}"), value: v.clone() }),
                        None => w.0.push(Piece::Var(format!("env:{name}"))),
                    }
                    i += rest.chars().count() + 2;
                    continue;
                }
                w.0.push(Piece::Lit("%".into()));
            }
            '*' | '?' => {
                w.0.glob = true;
                w.0.push(Piece::Lit(c.to_string()));
            }
            c => w.0.push(Piece::Lit(c.to_string())),
        }
        i += 1;
    }
    finish(&mut cur, src.len(), &mut out);
    out
}
