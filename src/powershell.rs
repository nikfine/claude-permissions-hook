//! tree-sitter-powershell tree walk: simple commands, words, state.

use std::ops::Range;

use tree_sitter::{Node, Parser};

use crate::analyze::{emit, join, maybe, piped_file, report_errors, sequence, span, text, Ctx, Env, Outcome, RawCommand, Stdin};
use crate::model::*;

pub fn run(ctx: &mut Ctx, env: Env, src: &str) -> Outcome {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_powershell::LANGUAGE.into()).expect("powershell grammar");
    let Some(tree) = parser.parse(src, None) else {
        ctx.unparsed(0..src.len(), "powershell: parser returned no tree");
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

fn segments(node: Node, out: &mut Vec<Range<usize>>) {
    match node.kind() {
        "program" | "statement_list" => {
            for child in named(node) {
                if !matches!(child.kind(), "empty_statement" | "comment") {
                    segments(child, out);
                }
            }
        }
        "pipeline" if named(node).iter().any(|c| c.kind() == "pipeline_chain_tail") => {
            for child in named(node) {
                if child.kind() != "pipeline_chain_tail" {
                    out.push(span(child));
                }
            }
        }
        _ => out.push(span(node)),
    }
}

#[derive(Clone, Default)]
struct Io {
    redirects: Vec<Redirect>,
    stdin: Option<Stdin>,
}

fn named(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// Single-child expression wrappers: down to the meaningful node.
const WRAPPERS: &[&str] = &[
    "unary_expression",
    "array_literal_expression",
    "range_expression",
    "format_expression",
    "multiplicative_expression",
    "additive_expression",
    "comparison_expression",
    "bitwise_expression",
    "logical_expression",
    "pipeline",
    "pipeline_chain",
    "argument_expression",
    "string_literal",
];

fn unwrap(mut node: Node) -> Node {
    while WRAPPERS.contains(&node.kind()) && node.named_child_count() == 1 {
        node = node.named_child(0).expect("one child");
    }
    node
}

/// Automatic variables: PowerShell sets the value itself.
const AUTOMATIC: &[&str] = &[
    "_", "psitem", "args", "input", "this", "psscriptroot", "pwd", "home", "pscommandpath", "myinvocation", "lastexitcode", "matches",
    "error", "host", "pid", "profile", "pshome", "psboundparameters", "foreach", "switch", "sender", "event", "eventargs",
];

/// `$Foo`, `${Foo}`, `$script:Foo` → `foo`; `$env:TEMP` → `env:temp`.
pub fn var_name(t: &str) -> String {
    let t = t.trim_start_matches(['$', '@']);
    let t = t.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(t);
    let lower = t.to_lowercase();
    for scope in ["script:", "global:", "local:", "private:", "using:"] {
        if let Some(rest) = lower.strip_prefix(scope) {
            return rest.to_string();
        }
    }
    lower
}

fn var_piece(t: &str, env: &Env) -> Vec<Piece> {
    if t.starts_with('@') {
        return vec![Piece::Var(var_name(t))];
    }
    let name = var_name(t);
    match name.as_str() {
        "null" => return vec![Piece::Lit(String::new())],
        "true" => return vec![Piece::Lit("True".into())],
        "false" => return vec![Piece::Lit("False".into())],
        n if AUTOMATIC.contains(&n) => return vec![Piece::Var(name)],
        _ => {}
    }
    match env.var(&name) {
        Some(v) => vec![Piece::Assigned { name, value: v.clone() }],
        None => vec![Piece::Var(name)],
    }
}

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
            "program" | "statement_list" | "statement_block" | "script_block_body" | "named_block_list" | "named_block" => {
                let kids = named(node).into_iter().filter(|c| !matches!(c.kind(), "empty_statement" | "comment" | "param_block")).collect();
                self.seq(kids, env, io)
            }
            "pipeline" => self.pipeline(node, env, io),
            "pipeline_chain" => self.chain(node, env, io),
            "command" => self.command(node, env, io),
            "assignment_expression" => {
                let mut env = env;
                self.assign(node, &mut env);
                Outcome::same(env)
            }
            "if_statement" => self.if_stmt(node, env, io),
            "foreach_statement" => self.foreach(node, env, io),
            "while_statement" | "do_statement" | "for_statement" | "switch_statement" | "trap_statement" => self.loop_stmt(node, env, io),
            "try_statement" => self.try_stmt(node, env, io),
            "function_statement" | "class_statement" => self.function(node, env),
            "script_block_expression" | "script_block" => {
                let o = self.seq(named(node), env.clone(), io);
                maybe(&env, o)
            }
            "flow_control_statement" => {
                let o = self.seq(named(node), env.clone(), io);
                let word = self.text(node).split_whitespace().next().unwrap_or("").to_lowercase();
                if matches!(word.as_str(), "exit" | "return" | "throw") { Outcome::unreachable() } else { Outcome::same(o.next().unwrap_or(env)) }
            }
            "empty_statement" | "comment" | "ERROR" | "param_block" => Outcome::same(env),
            _ => {
                // Expressions: commands inside parentheses and subexpressions are executed.
                let o = self.seq(named(node), env.clone(), io);
                Outcome::same(o.next().unwrap_or(env))
            }
        }
    }

    fn pipeline(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let kids = named(node);
        let Some(&first) = kids.first() else { return Outcome::same(env) };
        let mut o = self.stmt(first, env.clone(), io);
        let mut i = 1;
        while i + 1 < kids.len() {
            let op = self.text(kids[i]).trim().to_string();
            let right = kids[i + 1];
            o = if op == "&&" {
                let ro = self.stmt(right, o.ok.clone().unwrap_or_else(|| env.clone()), io);
                Outcome { ok: ro.ok, fail: join(o.fail, ro.fail) }
            } else {
                let ro = self.stmt(right, o.fail.clone().unwrap_or_else(|| env.clone()), io);
                Outcome { ok: join(o.ok, ro.ok), fail: ro.fail }
            };
            i += 2;
        }
        o
    }

    fn chain(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let kids = named(node);
        if kids.len() == 1 {
            return self.stmt(kids[0], env, io);
        }
        let mut cur = env;
        let mut piped = None;
        for (i, child) in kids.into_iter().enumerate() {
            let io = if i == 0 { io.clone() } else { Io { redirects: io.redirects.clone(), stdin: Some(Stdin::Pipe(piped.take())) } };
            let before = self.ctx.analysis.parts.len();
            let o = self.stmt(child, cur.clone(), &io);
            piped = piped_file(&self.ctx.analysis.parts[before..]);
            cur = o.next().unwrap_or(cur);
        }
        Outcome::same(cur)
    }

    fn command(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut dot = false;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "command_invokation_operator" && self.text(child).trim() == "." {
                dot = true;
            }
        }
        let name = match node.child_by_field_name("command_name") {
            Some(n) => self.name_word(n, &env),
            None => return Outcome::same(env),
        };
        let mut args = Vec::new();
        let mut redirects = io.redirects.clone();
        if let Some(elements) = node.child_by_field_name("command_elements") {
            for child in named(elements) {
                self.element(child, &env, &mut args, &mut redirects);
            }
        }
        let raw = RawCommand {
            shell: Shell::PowerShell,
            name,
            args,
            env: Vec::new(),
            redirects,
            stdin: io.stdin.clone().unwrap_or(Stdin::Inherit),
            span: span(node),
            dot,
        };
        emit(self.ctx, env, raw)
    }

    fn name_word(&mut self, node: Node, env: &Env) -> Word {
        match node.kind() {
            "command_name" => Word::lit(&unescape_bt(self.text(node))),
            "command_name_expr" => match node.named_child(0) {
                Some(inner) if matches!(inner.kind(), "command_name" | "path_command_name") => self.name_word(inner, env),
                Some(inner) => self.word(inner, env),
                None => Word::lit(self.text(node)),
            },
            "path_command_name" => {
                let mut w = Word { raw: self.text(node).to_string(), ..Default::default() };
                for child in named(node) {
                    match child.kind() {
                        "variable" | "braced_variable" => w.push_all(var_piece(self.text(child), env)),
                        _ => w.push(Piece::Lit(self.text(child).to_string())),
                    }
                }
                w
            }
            _ => self.word(node, env),
        }
    }

    fn element(&mut self, node: Node, env: &Env, args: &mut Vec<Word>, redirects: &mut Vec<Redirect>) {
        match node.kind() {
            "command_argument_sep" | "comment" => {}
            "command_parameter" => args.push(Word::lit(self.text(node))),
            "redirection" => {
                let mut op = String::new();
                let mut target = None;
                for child in named(node) {
                    match child.kind() {
                        "file_redirection_operator" | "merging_redirection_operator" => op = self.text(child).trim().to_string(),
                        "redirected_file_name" => {
                            let inner = named(child).into_iter().find(|c| c.kind() != "command_argument_sep");
                            target = inner.map(|c| self.word(c, env));
                        }
                        _ => {}
                    }
                }
                redirects.push(Redirect { op, target });
            }
            "redirections" => {
                for child in named(node) {
                    self.element(child, env, args, redirects);
                }
            }
            "array_literal_expression" if node.named_child_count() > 1 => {
                for child in named(node) {
                    args.push(self.word(child, env));
                }
            }
            "stop_parsing" => {
                let t = self.text(node).trim_start_matches("--%");
                args.extend(t.split_whitespace().map(Word::lit));
            }
            _ => args.push(self.word(node, env)),
        }
    }

    fn word(&mut self, node: Node, env: &Env) -> Word {
        let mut w = Word { raw: self.text(node).to_string(), pieces: Vec::new(), glob: false };
        self.pieces(node, env, &mut w);
        if w.pieces.iter().any(|p| matches!(p, Piece::Lit(s) if s.contains(['*', '?', '['])) ) {
            w.glob = true;
        }
        w
    }

    fn pieces(&mut self, node: Node, env: &Env, w: &mut Word) {
        let node = unwrap(node);
        let t = self.text(node).to_string();
        match node.kind() {
            "generic_token" | "verbatim_command_argument" => w.push(Piece::Lit(unescape_bt(&t))),
            "command_parameter" | "integer_literal" | "real_literal" | "decimal_integer_literal" | "hexadecimal_integer_literal" | "simple_name" => {
                w.push(Piece::Lit(t))
            }
            "verbatim_string_characters" => {
                let inner = t.get(1..t.len().saturating_sub(1)).unwrap_or("");
                w.push(Piece::Lit(inner.replace("''", "'")));
            }
            "verbatim_here_string_characters" => w.push(Piece::Lit(here_body(&t).to_string())),
            "expandable_string_literal" => {
                let (start, end) = (node.start_byte() + 1, node.end_byte().saturating_sub(1).max(node.start_byte() + 1));
                self.gaps(node, env, w, start, end);
            }
            "expandable_here_string_literal" => {
                let body = here_body(&t);
                let offset = t.find(body).unwrap_or(0);
                let start = node.start_byte() + offset;
                self.gaps(node, env, w, start, start + body.len());
            }
            "variable" | "braced_variable" => w.push_all(var_piece(&t, env)),
            "sub_expression" | "parenthesized_expression" | "array_expression" | "script_block_expression" | "script_block" => {
                self.stmt(node, env.clone(), &Io::default());
                w.push(Piece::Subst(t));
            }
            _ => {
                // Expression: value is not literal, but commands inside are executed.
                self.stmt(node, env.clone(), &Io::default());
                w.push(Piece::Subst(t));
            }
        }
    }

    fn gaps(&mut self, node: Node, env: &Env, w: &mut Word, start: usize, end: usize) {
        let mut pos = start;
        for child in named(node) {
            if child.start_byte() < pos || child.end_byte() > end {
                continue;
            }
            if child.start_byte() > pos {
                w.push(Piece::Lit(unescape_dq(&self.src[pos..child.start_byte()])));
            }
            match child.kind() {
                "variable" | "braced_variable" => w.push_all(var_piece(self.text(child), env)),
                _ => {
                    self.stmt(child, env.clone(), &Io::default());
                    w.push(Piece::Subst(self.text(child).to_string()));
                }
            }
            pos = child.end_byte();
        }
        if end > pos {
            w.push(Piece::Lit(unescape_dq(&self.src[pos..end])));
        }
    }

    fn assign(&mut self, node: Node, env: &mut Env) {
        let kids = named(node);
        let target = kids.first().map(|l| unwrap(*l)).and_then(|l| if l.kind() == "left_assignment_expression" { l.named_child(0).map(unwrap) } else { Some(l) });
        if let Some(t) = target.filter(|t| matches!(t.kind(), "member_access" | "element_access")) {
            // `$o.Name = …`, `$a[0] = …` change a variable's object. `(Get-Item f).LastWriteTime = …`,
            // `[IO.File]::X = …` change a file, a static property, anything: the model does not see that action.
            let mut root = t;
            while matches!(root.kind(), "member_access" | "element_access") {
                let Some(first) = root.named_child(0).map(unwrap) else { break };
                root = first;
            }
            // The console encoding of this session: a common, harmless preamble of agent commands.
            let target_text = self.text(t).to_lowercase().replace("system.", "");
            let harmless = matches!(target_text.as_str(), "[console]::outputencoding" | "[console]::inputencoding");
            if !matches!(root.kind(), "variable" | "braced_variable") && !harmless {
                self.ctx.unparsed(span(t), format!("assignment to a property of a non-variable: {}", self.text(t)));
            }
            // Commands inside the target (`(Get-Item f)`, `$a[$(…)]`) run too.
            self.stmt(t, env.clone(), &Io::default());
        }
        let name = target.and_then(|l| matches!(l.kind(), "variable" | "braced_variable").then(|| var_name(self.text(l))));
        let op = kids.iter().find(|c| c.kind() == "assignement_operator").map(|c| self.text(*c).trim().to_string()).unwrap_or_default();
        let value = node.child_by_field_name("value");
        let leaf = value.map(unwrap);
        let word = match leaf {
            Some(l) if matches!(l.kind(), "verbatim_string_characters" | "expandable_string_literal" | "verbatim_here_string_characters" | "expandable_here_string_literal" | "integer_literal" | "decimal_integer_literal" | "real_literal" | "variable" | "generic_token") => {
                Some(self.word(l, env))
            }
            _ => {
                if let Some(v) = value {
                    self.stmt(v, env.clone(), &Io::default());
                }
                None
            }
        };
        let word = if op == "=" { word } else { None };
        let Some(name) = name else { return };
        if name == "erroractionpreference" {
            env.errexit = word.as_ref().and_then(Word::literal).is_some_and(|v| v.eq_ignore_ascii_case("stop"));
        }
        self.ctx.set_var(env, &name, word.map(|w| w.pieces));
    }

    fn if_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let cond = node.child_by_field_name("condition");
        let co = match cond {
            Some(c) => self.stmt(c, env.clone(), io),
            None => Outcome::same(env.clone()),
        };
        let mut outs = Vec::new();
        let mut else_env = co.fail.clone();
        let mut has_else = false;
        for child in named(node) {
            if Some(child) == cond {
                continue;
            }
            match child.kind() {
                "statement_block" => outs.push(self.stmt(child, co.ok.clone().unwrap_or_else(|| env.clone()), io).any()),
                "elseif_clauses" => {
                    for clause in named(child) {
                        let start = else_env.clone().unwrap_or_else(|| env.clone());
                        let c = clause.child_by_field_name("condition");
                        let o = match c {
                            Some(c) => self.stmt(c, start.clone(), io),
                            None => Outcome::same(start.clone()),
                        };
                        for b in named(clause).into_iter().filter(|b| b.kind() == "statement_block") {
                            outs.push(self.stmt(b, o.ok.clone().unwrap_or_else(|| start.clone()), io).any());
                        }
                        else_env = o.fail;
                    }
                }
                "else_clause" => {
                    has_else = true;
                    let start = else_env.clone().unwrap_or_else(|| env.clone());
                    outs.push(self.seq(named(child), start, io).any());
                }
                _ => {}
            }
        }
        if !has_else {
            outs.push(else_env);
        }
        Outcome::same(outs.into_iter().fold(None, join).unwrap_or(env))
    }

    fn foreach(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut start = env.clone();
        let mut body = None;
        let mut var_done = false;
        for child in named(node) {
            match child.kind() {
                "variable" if !var_done => {
                    var_done = true;
                    let name = var_name(self.text(child));
                    self.ctx.set_var(&mut start, &name, None);
                }
                "statement_block" => body = Some(child),
                _ => {
                    self.stmt(child, env.clone(), io);
                }
            }
        }
        let bo = match body {
            Some(b) => self.stmt(b, start.clone(), io),
            None => Outcome::same(start.clone()),
        };
        Outcome::same(join(Some(start), bo.any()).expect("env"))
    }

    fn loop_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let mut after = Some(env.clone());
        for child in named(node) {
            let o = self.stmt(child, env.clone(), io);
            after = join(after, o.any());
        }
        Outcome::same(after.unwrap_or(env))
    }

    fn try_stmt(&mut self, node: Node, env: Env, io: &Io) -> Outcome {
        let kids = named(node);
        let mut after = None;
        let mut cur = env.clone();
        for (i, child) in kids.into_iter().enumerate() {
            let o = self.stmt(child, cur.clone(), io);
            if i == 0 {
                after = o.any();
                cur = Env::union(&env, &after.clone().unwrap_or_else(|| env.clone()));
            } else {
                after = join(after, o.any());
            }
        }
        Outcome::same(after.unwrap_or(env))
    }

    fn function(&mut self, node: Node, mut env: Env) -> Outcome {
        let mut names = Vec::new();
        collect_assigned(node, self.src, &mut names);
        for n in names {
            self.ctx.tainted.insert(n.clone());
            if env.vars.contains_key(&n) {
                env.set(&n, None);
            }
        }
        for child in named(node) {
            self.stmt(child, env.clone(), &Io::default());
        }
        Outcome::same(env)
    }
}

fn collect_assigned(node: Node, src: &str, out: &mut Vec<String>) {
    if node.kind() == "assignment_expression"
        && let Some(left) = node.named_child(0)
    {
        let mut l = unwrap(left);
        if l.kind() == "left_assignment_expression"
            && let Some(c) = l.named_child(0)
        {
            l = unwrap(c);
        }
        if matches!(l.kind(), "variable" | "braced_variable") {
            out.push(var_name(text(l, src)));
        }
    }
    for child in named(node) {
        collect_assigned(child, src, out);
    }
}

/// Here-string body: without `@'`/`@"` plus newline and without newline plus `'@`/`"@`.
fn here_body(t: &str) -> &str {
    let start = t.find('\n').map(|i| i + 1).unwrap_or(2.min(t.len()));
    let end = t.rfind('\n').filter(|&i| i >= start).unwrap_or(t.len().saturating_sub(2).max(start));
    t[start..end].trim_end_matches('\r')
}

fn backtick(c: char) -> char {
    match c {
        '0' => '\0',
        'a' => '\x07',
        'b' => '\x08',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        c => c,
    }
}

fn unescape_bt(t: &str) -> String {
    let mut out = String::new();
    let mut chars = t.chars();
    while let Some(c) = chars.next() {
        if c == '`' {
            if let Some(n) = chars.next() {
                out.push(backtick(n));
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_dq(t: &str) -> String {
    let mut out = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                if let Some(n) = chars.next() {
                    out.push(backtick(n));
                }
            }
            '"' if chars.peek() == Some(&'"') => {
                chars.next();
                out.push('"');
            }
            c => out.push(c),
        }
    }
    out
}
