//! tree-sitter-bash tree walk: simple commands, words, state.

use std::ops::Range;

use tree_sitter::{Node, Parser};

use crate::analyze::{emit, is_ident, join, piped_file, report_errors, sequence, span, text, Ctx, Env, Outcome, RawCommand, Stdin};
use crate::model::*;

pub fn run(ctx: &mut Ctx, env: Env, src: &str) -> Outcome {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).expect("bash grammar");
    let Some(tree) = parser.parse(src, None) else {
        ctx.unparsed(0..src.len(), "bash: parser returned no tree");
        return Outcome::same(env);
    };
    let root = tree.root_node();
    if ctx.is_top() {
        let mut ranges = Vec::new();
        segments(root, &mut ranges);
        ctx.analysis.segments = ranges.into_iter().map(|r| Segment { text: src[r.clone()].to_string(), span: r }).collect();
    }
    report_errors(ctx, root, src);
    let mut w = Walker { ctx, src };
    w.stmt(root, env, &Io::default())
}

// --- segments ----------------------------------------------------------------------------------

/// Node containing a top-level `&&`/`||`. The grammar parses `a && b | c` as
/// `(a && b) | c`, and `a && b 2>&1` as `(a && b) 2>&1`: such nodes are split too.
fn splittable(node: Node) -> bool {
    match node.kind() {
        "list" => true,
        "pipeline" => node.named_child(0).is_some_and(splittable),
        "redirected_statement" => node.child_by_field_name("body").is_some_and(splittable),
        _ => false,
    }
}

fn segments(node: Node, out: &mut Vec<Range<usize>>) {
    match node.kind() {
        "program" => {
            for child in named(node) {
                if !matches!(child.kind(), "comment" | "heredoc_body") {
                    segments(child, out);
                }
            }
        }
        "list" => {
            for child in named(node) {
                segments(child, out);
            }
        }
        "pipeline" | "redirected_statement" if splittable(node) => {
            let first = if node.kind() == "pipeline" { node.named_child(0) } else { node.child_by_field_name("body") };
            if let Some(first) = first {
                segments(first, out);
            }
            if let Some(last) = out.last_mut() {
                last.end = node.end_byte();
            }
        }
        _ => out.push(span(node)),
    }
}

// --- walk --------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Io {
    redirects: Vec<Redirect>,
    stdin: Option<Stdin>,
}

/// Code in the line tail after `<<EOF` and the operator before it: `&&`, `||` or `|`.
struct Tail<'t> {
    node: Node<'t>,
    op: String,
}

fn named(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// Children with field `field` and without it.
fn by_field<'t>(node: Node<'t>, field: &str) -> (Vec<Node<'t>>, Vec<Node<'t>>) {
    let mut with = Vec::new();
    let mut without = Vec::new();
    let mut cursor = node.walk();
    for (i, child) in node.children(&mut cursor).enumerate() {
        if !child.is_named() {
            continue;
        }
        if node.field_name_for_child(i as u32) == Some(field) {
            with.push(child);
        } else {
            without.push(child);
        }
    }
    (with, without)
}

const SPECIAL_VARS: &[&str] = &["@", "*", "#", "?", "-", "$", "!", "0", "_"];

struct Walker<'c, 'a> {
    ctx: &'c mut Ctx<'a>,
    src: &'c str,
}

impl Walker<'_, '_> {
    fn text(&self, node: Node) -> &str {
        text(node, self.src)
    }

    fn seq(&mut self, nodes: Vec<Node>, env: Env, io: &Io) -> Outcome {
        sequence(nodes, env, |n, e| self.stmt(n, e, io))
    }

    fn stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        match node.kind() {
            "program" | "compound_statement" | "do_group" => self.seq(named(node), env, io),
            "list" => self.list(node, env, io),
            "pipeline" => self.pipeline(node, env, io),
            "redirected_statement" => self.redirected(node, env, io),
            "command" => self.command(node, env, io),
            "subshell" => {
                self.seq(named(node), env.clone(), io);
                Outcome::same(env)
            }
            "variable_assignment" => {
                let mut env = env;
                self.assign(node, &mut env);
                Outcome::same(env)
            }
            "variable_assignments" => {
                let mut env = env;
                for child in named(node) {
                    self.assign(child, &mut env);
                }
                Outcome::same(env)
            }
            "declaration_command" => {
                let mut env = env;
                for child in named(node) {
                    if child.kind() == "variable_assignment" {
                        self.assign(child, &mut env);
                    } else {
                        self.scan(child, &env);
                    }
                }
                Outcome::same(env)
            }
            "unset_command" => {
                let mut env = env;
                for child in named(node) {
                    let w = self.word(child, &env);
                    if let Some(name) = w.literal().filter(|n| is_ident(n)) {
                        self.ctx.set_var(&mut env, &name, None);
                    }
                }
                Outcome::same(env)
            }
            "negated_command" => self.seq(named(node), env, io).swap(),
            "if_statement" => self.if_stmt(node, env, io),
            "while_statement" => self.while_stmt(node, env, io),
            "for_statement" | "c_style_for_statement" | "select_statement" => self.for_stmt(node, env, io),
            "case_statement" => self.case_stmt(node, env, io),
            "function_definition" => self.function(node, env),
            "comment" | "heredoc_body" | "ERROR" => Outcome::same(env),
            k => {
                // Unknown node: substitutions inside are parsed, and commands outside substitutions are not data.
                if hides_commands(node) {
                    self.ctx.unparsed(span(node), format!("unsupported construct: {k}"));
                }
                self.scan(node, &env);
                Outcome::same(env)
            }
        }
    }

    fn list(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let kids = named(node);
        let (Some(&left), Some(&right)) = (kids.first(), kids.last()) else { return Outcome::same(env) };
        let mut cursor = node.walk();
        let op = node.children(&mut cursor).find(|c| !c.is_named()).map(|c| c.kind().to_string()).unwrap_or_default();
        let lo = self.stmt(left, env.clone(), io);
        self.chain(lo, &op, right, env, io)
    }

    /// Right side of `&&`/`||`/`;` after a left side with outcome `lo`.
    fn chain(&mut self, lo: Outcome, op: &str, right: Node, env: Env, io: &Io) -> Outcome {
        match op {
            "&&" => {
                let ro = self.stmt(right, lo.ok.clone().unwrap_or(env), io);
                Outcome { ok: ro.ok, fail: join(lo.fail, ro.fail) }
            }
            "||" => {
                let ro = self.stmt(right, lo.fail.clone().unwrap_or(env), io);
                Outcome { ok: join(lo.ok, ro.ok), fail: ro.fail }
            }
            _ => {
                let next = lo.next().unwrap_or(env);
                self.stmt(right, next, io)
            }
        }
    }

    /// Line tail after `<<EOF`: the grammar puts `&& …`, `|| …`, `| …` inside `heredoc_redirect`. This is code:
    /// parsed after the command the heredoc belongs to.
    fn tails(&mut self, mut o: Outcome, tails: Vec<Tail>, env: &Env, io: &Io) -> Outcome {
        for t in tails {
            o = match t.op.as_str() {
                "|" => {
                    let start = o.next().unwrap_or_else(|| env.clone());
                    let pio = Io { redirects: io.redirects.clone(), stdin: Some(Stdin::Pipe(None)) };
                    let po = self.stmt(t.node, start.clone(), &pio);
                    Outcome::same(Env::union(&start, &po.next().unwrap_or(start.clone())))
                }
                op => self.chain(o, op, t.node, env.clone(), io),
            };
        }
        o
    }

    fn pipeline(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut cur = env.clone();
        let mut piped = None;
        for (i, child) in named(node).into_iter().enumerate() {
            let io = if i == 0 { io.clone() } else { Io { redirects: io.redirects.clone(), stdin: Some(Stdin::Pipe(piped.take())) } };
            let before = self.ctx.analysis.parts.len();
            let o = self.stmt(child, cur.clone(), &io);
            piped = piped_file(&self.ctx.analysis.parts[before..]);
            cur = o.next().unwrap_or(cur);
        }
        // Pipeline stages are subshells: the directory is either the previous one or (`a && cd x | b`) changed before the pipeline.
        Outcome::same(Env::union(&env, &cur))
    }

    fn redirected(&mut self, node: Node, env: Env, outer: &Io) -> Outcome {
        let mut io = outer.clone();
        let mut tails = Vec::new();
        let (redirects, _) = by_field(node, "redirect");
        for r in redirects {
            self.redirect(r, &env, &mut io, &mut tails);
        }
        let o = match node.child_by_field_name("body") {
            Some(body) => self.stmt(body, env.clone(), &io),
            None => Outcome::same(env.clone()),
        };
        self.tails(o, tails, &env, outer)
    }

    fn redirect<'t>(&mut self, node: Node<'t>, env: &Env, io: &mut Io, tails: &mut Vec<Tail<'t>>) {
        match node.kind() {
            "heredoc_redirect" => {
                let mut body = String::new();
                let mut cursor = node.walk();
                let children: Vec<(Option<&str>, Node)> =
                    node.children(&mut cursor).enumerate().map(|(i, c)| (node.field_name_for_child(i as u32), c)).collect();
                let mut op = String::new();
                // Data only by a node whitelist; the rest is code or "did not parse".
                for (field, child) in children {
                    if !child.is_named() {
                        op = child.kind().to_string();
                        continue;
                    }
                    match (field, child.kind()) {
                        (_, "heredoc_start" | "heredoc_end" | "ERROR") => {}
                        (_, "heredoc_body") => {
                            // Substitutions in an unquoted heredoc are executed.
                            self.scan(child, env);
                            body = self.text(child).to_string();
                        }
                        (_, "pipeline") => tails.push(Tail { node: child, op: "|".into() }),
                        (Some("right"), _) => tails.push(Tail { node: child, op: std::mem::take(&mut op) }),
                        (_, k) if k.ends_with("_redirect") => self.redirect(child, env, io, tails),
                        (_, k) => self.ctx.unparsed(span(child), format!("unsupported construct after heredoc start: {k}")),
                    }
                }
                io.redirects.push(Redirect { op: "<<".into(), target: None });
                io.stdin = Some(Stdin::Text(body));
            }
            "herestring_redirect" => {
                let w = named(node).into_iter().next().map(|c| self.word(c, env));
                io.stdin = Some(Stdin::Text(w.as_ref().map(Word::nested_source).unwrap_or_default()));
                io.redirects.push(Redirect { op: "<<<".into(), target: w });
            }
            _ => {
                let target = node.child_by_field_name("destination").map(|d| self.word(d, env));
                let full = self.text(node);
                let op = match node.child_by_field_name("destination") {
                    Some(d) => full[..d.start_byte() - node.start_byte()].trim().to_string(),
                    None => full.trim().to_string(),
                };
                // `bash < x.sh`: the file is the script, as in `cat x.sh | bash`.
                if matches!(op.as_str(), "<" | "0<")
                    && let Some(t) = &target
                {
                    io.stdin = Some(match t.literal().as_deref() {
                        Some("/dev/null") => Stdin::Text(String::new()),
                        _ => Stdin::Pipe(Some(crate::analyze::Piped { path: t.clone(), cwd: env.cwd.clone() })),
                    });
                }
                io.redirects.push(Redirect { op, target });
            }
        }
    }

    fn command(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut prefix = Vec::new();
        let mut name = None;
        let mut args = Vec::new();
        let outer = io;
        let mut io = io.clone();
        let mut tails = Vec::new();
        let mut cursor = node.walk();
        let children: Vec<(Option<&str>, Node)> =
            node.children(&mut cursor).enumerate().map(|(i, c)| (node.field_name_for_child(i as u32), c)).collect();
        for (field, child) in children {
            if !child.is_named() {
                continue;
            }
            match (field, child.kind()) {
                (_, "variable_assignment") => {
                    let n = child.child_by_field_name("name").map(|n| self.text(n).to_string()).unwrap_or_default();
                    let v = match child.child_by_field_name("value") {
                        Some(v) => self.word(v, &env),
                        None => Word::lit(""),
                    };
                    prefix.push((n, v));
                }
                (Some("name"), _) => {
                    let inner = child.named_child(0).unwrap_or(child);
                    name = Some(self.word(inner, &env));
                }
                (Some("argument"), _) => args.push(self.word(child, &env)),
                (_, k) if k.ends_with("_redirect") => self.redirect(child, &env, &mut io, &mut tails),
                _ => self.scan(child, &env),
            }
        }
        let Some(name) = name else {
            // Assignments only: `A=1 B=2`.
            let mut after = env.clone();
            for (n, v) in prefix {
                self.ctx.set_var(&mut after, &n, Some(v.pieces));
            }
            return self.tails(Outcome::same(after), tails, &env, outer);
        };
        let raw = RawCommand {
            shell: Shell::Bash,
            name,
            args,
            env: prefix,
            redirects: io.redirects,
            stdin: io.stdin.unwrap_or(Stdin::Inherit),
            span: span(node),
            dot: false,
        };
        let o = emit(self.ctx, env.clone(), raw);
        self.tails(o, tails, &env, outer)
    }

    fn assign(&mut self, node: Node, env: &mut Env) {
        let Some(name_node) = node.child_by_field_name("name") else { return };
        let value = node.child_by_field_name("value");
        let word = value.map(|v| self.word(v, env));
        if name_node.kind() != "variable_name" {
            // a[0]=x: array element
            let base = self.text(name_node).split('[').next().unwrap_or("").to_string();
            self.ctx.set_var(env, &base, None);
            return;
        }
        let name = self.text(name_node).to_string();
        let append = self.text(node)[self.text(name_node).len()..].starts_with("+=");
        let value = match (value, word) {
            (Some(v), _) if v.kind() == "array" => None,
            (_, _) if append => None,
            (None, _) => Some(Vec::new()),
            (_, Some(w)) => Some(w.pieces),
            _ => None,
        };
        self.ctx.set_var(env, &name, value);
    }

    fn if_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let (conds, rest) = by_field(node, "condition");
        let co = self.seq(conds, env.clone(), io);
        let mut then = Vec::new();
        let mut clauses = Vec::new();
        for child in rest {
            match child.kind() {
                "elif_clause" | "else_clause" => clauses.push(child),
                _ => then.push(child),
            }
        }
        let then_o = self.seq(then, co.ok.clone().unwrap_or_else(|| env.clone()), io);
        let mut outs = vec![then_o.any()];
        let mut else_env = co.fail.clone();
        let mut has_else = false;
        for clause in clauses {
            let start = else_env.clone().unwrap_or_else(|| env.clone());
            if clause.kind() == "else_clause" {
                has_else = true;
                outs.push(self.seq(named(clause), start, io).any());
            } else {
                let (c, body) = by_field(clause, "condition");
                let o = self.seq(c, start.clone(), io);
                outs.push(self.seq(body, o.ok.clone().unwrap_or(start), io).any());
                else_env = o.fail;
            }
        }
        if !has_else {
            outs.push(else_env);
        }
        let after = outs.into_iter().fold(None, join).unwrap_or(env);
        Outcome::same(after)
    }

    fn while_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let (conds, _) = by_field(node, "condition");
        let co = self.seq(conds, env.clone(), io);
        let start = co.any().unwrap_or_else(|| env.clone());
        let bo = match node.child_by_field_name("body") {
            Some(body) => self.stmt(body, start, io),
            None => Outcome::same(start),
        };
        let after = join(Some(env), join(co.any(), bo.any())).expect("env");
        Outcome::same(after)
    }

    fn for_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut start = env.clone();
        let (values, _) = by_field(node, "value");
        for v in values {
            self.word(v, &env);
        }
        if let Some(var) = node.child_by_field_name("variable") {
            let name = self.text(var).to_string();
            self.ctx.set_var(&mut start, &name, None);
        }
        let mut body = None;
        for child in named(node) {
            if Some(child) == node.child_by_field_name("body") {
                body = Some(child);
            } else if child.kind() != "variable_name" {
                self.scan(child, &env);
            }
        }
        let bo = match body {
            Some(b) => self.stmt(b, start.clone(), io),
            None => Outcome::same(start.clone()),
        };
        Outcome::same(join(Some(start), bo.any()).expect("env"))
    }

    fn case_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        if let Some(v) = node.child_by_field_name("value") {
            self.word(v, &env);
        }
        let mut after = Some(env.clone());
        for item in named(node).into_iter().filter(|c| c.kind() == "case_item") {
            let (_, body) = by_field(item, "value");
            let o = self.seq(body, env.clone(), io);
            after = join(after, o.any());
        }
        Outcome::same(after.unwrap_or(env))
    }

    fn function(&mut self, node: Node, mut env: Env) -> Outcome {
        // Names assigned in the body may change on any call: never substitute them further on.
        let mut names = Vec::new();
        collect_assigned(node, self.src, &mut names);
        for n in names {
            self.ctx.tainted.insert(n.clone());
            if env.vars.contains_key(&n) {
                env.set(&n, None);
            }
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.stmt(body, env.clone(), &Io::default());
        }
        Outcome::same(env)
    }

    /// Substitutions inside a node are executed: parse their commands.
    fn scan(&mut self, node: Node, env: &Env) {
        for child in named(node) {
            match child.kind() {
                "command_substitution" | "process_substitution" => {
                    self.seq(named(child), env.clone(), &Io::default());
                }
                _ => self.scan(child, env),
            }
        }
    }

    // --- words ---------------------------------------------------------------------------------

    fn word(&mut self, node: Node, env: &Env) -> Word {
        let mut w = Word { raw: self.text(node).to_string(), pieces: Vec::new(), glob: false };
        self.pieces(node, env, &mut w, false);
        w
    }

    fn pieces(&mut self, node: Node, env: &Env, w: &mut Word, quoted: bool) {
        let t = self.text(node).to_string();
        match node.kind() {
            "word" => {
                if !quoted && (t == "~" || t.starts_with("~/")) {
                    w.push(Piece::Var("~".into()));
                    w.push(Piece::Lit(unescape_word(&t[1..])));
                } else {
                    if !quoted && has_glob(&t) {
                        w.glob = true;
                    }
                    w.push(Piece::Lit(if quoted { t } else { unescape_word(&t) }));
                }
            }
            "number" => w.push(Piece::Lit(t)),
            "raw_string" => w.push(Piece::Lit(t.get(1..t.len().saturating_sub(1)).unwrap_or("").to_string())),
            "ansi_c_string" => w.push(Piece::Lit(unescape_ansi(t.get(2..t.len().saturating_sub(1)).unwrap_or("")))),
            "string" | "translated_string" => {
                let open = if t.starts_with('$') { 2 } else { 1 };
                let start = node.start_byte() + open;
                let end = node.end_byte().saturating_sub(1).max(start);
                self.gaps(node, env, w, start, end, true);
            }
            "string_content" => w.push(Piece::Lit(unescape_dq(&t))),
            "simple_expansion" => {
                let name = t.trim_start_matches('$');
                w.push_all(var_piece(name, env));
            }
            "expansion" => {
                let inner = t.strip_prefix("${").and_then(|x| x.strip_suffix('}')).unwrap_or("");
                if is_ident(inner) || SPECIAL_VARS.contains(&inner) || inner.chars().all(|c| c.is_ascii_digit()) && !inner.is_empty() {
                    w.push_all(var_piece(inner, env));
                } else {
                    // ${X:-y}, ${#X}, ${X/a/b}: value is not literal.
                    self.scan(node, env);
                    let name: String = inner.trim_start_matches(['#', '!']).chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                    w.push(Piece::Var(if name.is_empty() { t.clone() } else { name }));
                }
            }
            "command_substitution" | "process_substitution" => {
                self.seq(named(node), env.clone(), &Io::default());
                w.push(Piece::Subst(t));
            }
            "arithmetic_expansion" => {
                self.scan(node, env);
                w.push(Piece::Subst(t));
            }
            "concatenation" => {
                let (start, end) = (node.start_byte(), node.end_byte());
                self.gaps(node, env, w, start, end, quoted);
            }
            _ => {
                self.scan(node, env);
                if node.named_child_count() == 0 {
                    if !quoted && has_glob(&t) {
                        w.glob = true;
                    }
                    w.push(Piece::Lit(t));
                } else {
                    w.push(Piece::Subst(t));
                }
            }
        }
    }

    /// Pieces between children are literals; children by their kind.
    fn gaps(&mut self, node: Node, env: &Env, w: &mut Word, start: usize, end: usize, dq: bool) {
        let mut pos = start;
        for child in named(node) {
            if child.start_byte() > pos {
                let gap = &self.src[pos..child.start_byte()];
                w.push(Piece::Lit(if dq { unescape_dq(gap) } else { unescape_word(gap) }));
            }
            self.pieces(child, env, w, dq);
            pos = child.end_byte();
        }
        if end > pos {
            let gap = &self.src[pos..end];
            w.push(Piece::Lit(if dq { unescape_dq(gap) } else { unescape_word(gap) }));
        }
    }
}

fn var_piece(name: &str, env: &Env) -> Vec<Piece> {
    if SPECIAL_VARS.contains(&name) || name.chars().all(|c| c.is_ascii_digit()) {
        return vec![Piece::Var(name.to_string())];
    }
    match env.var(name) {
        Some(v) => vec![Piece::Assigned { name: name.to_string(), value: v.clone() }],
        None => vec![Piece::Var(name.to_string())],
    }
}

/// Node contains commands outside substitutions (`scan` parses substitutions itself).
fn hides_commands(node: Node) -> bool {
    named(node).into_iter().any(|c| match c.kind() {
        "command_substitution" | "process_substitution" => false,
        "command" | "pipeline" | "list" | "redirected_statement" | "subshell" | "compound_statement" => true,
        _ => hides_commands(c),
    })
}

fn collect_assigned(node: Node, src: &str, out: &mut Vec<String>) {
    if node.kind() == "variable_assignment"
        && let Some(n) = node.child_by_field_name("name")
    {
        out.push(text(n, src).split('[').next().unwrap_or("").to_string());
    }
    if node.kind() == "for_statement"
        && let Some(v) = node.child_by_field_name("variable")
    {
        out.push(text(v, src).to_string());
    }
    for child in named(node) {
        collect_assigned(child, src, out);
    }
}

fn has_glob(t: &str) -> bool {
    let mut escaped = false;
    for c in t.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '*' | '?' | '[' => return true,
            _ => {}
        }
    }
    false
}

/// Unquoted word: `\x` → `x`.
fn unescape_word(t: &str) -> String {
    let mut out = String::new();
    let mut chars = t.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') | None => {}
                Some(n) => out.push(n),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Inside `"..."`: `\` escapes only `$`, `` ` ``, `"`, `\` and newline.
fn unescape_dq(t: &str) -> String {
    let mut out = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('$' | '`' | '"' | '\\') => out.push(chars.next().expect("peeked")),
                Some('\n') => {
                    chars.next();
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_ansi(t: &str) -> String {
    let mut out = String::new();
    let mut chars = t.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some(n) => out.push(n),
            None => {}
        }
    }
    out
}
