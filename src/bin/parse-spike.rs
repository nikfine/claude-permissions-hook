//! Stage 1, spike: share of corpus commands that tree-sitter parses with ERROR/MISSING nodes.
//!
//!   cargo run --release --bin parse-spike [-- corpus/all.jsonl]
//!
//! Writes failures to corpus/parse-failures.jsonl (private, outside git) and a summary to stdout.
//! Nested `sh -c "..."` are not parsed here: top level only.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use tree_sitter::{Node, Parser};

#[derive(Deserialize)]
struct Entry {
    id: String,
    tool: String,
    command: String,
    project: String,
    decision: String,
}

#[derive(Default)]
struct Stats {
    total: usize,
    failed: usize,
    loud_total: usize,
    loud_failed: usize,
    parse_time: Duration,
    max_time: Duration,
}

/// First ERROR or MISSING node in traversal order.
fn first_error(node: Node) -> Option<Node> {
    if node.is_error() || node.is_missing() {
        return Some(node);
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    node.children(&mut cursor).find_map(first_error)
}

fn count_errors(node: Node) -> usize {
    if !node.has_error() {
        return 0;
    }
    let own = usize::from(node.is_error() || node.is_missing());
    let mut cursor = node.walk();
    own + node.children(&mut cursor).map(count_errors).sum::<usize>()
}

/// Text snippet around a byte offset, on char boundaries.
fn snippet(text: &str, start: usize, end: usize) -> String {
    let mut from = start.saturating_sub(40);
    while !text.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = (end.max(start) + 40).min(text.len());
    while !text.is_char_boundary(to) {
        to += 1;
    }
    let mut mid = start.min(text.len());
    while !text.is_char_boundary(mid) {
        mid -= 1;
    }
    format!("{}⟦{}", &text[from..mid], &text[mid..to])
}

fn main() {
    let input = std::env::args().nth(1).unwrap_or_else(|| "corpus/all.jsonl".into());
    let reader = BufReader::new(File::open(&input).unwrap_or_else(|e| panic!("{input}: {e}")));
    let mut out = BufWriter::new(File::create("corpus/parse-failures.jsonl").expect("corpus/parse-failures.jsonl"));

    let mut bash = Parser::new();
    bash.set_language(&tree_sitter_bash::LANGUAGE.into()).expect("bash grammar");
    let mut pwsh = Parser::new();
    pwsh.set_language(&tree_sitter_powershell::LANGUAGE.into()).expect("powershell grammar");

    let mut stats: BTreeMap<String, Stats> = BTreeMap::new();
    let mut kinds: BTreeMap<(String, String), usize> = BTreeMap::new();

    for line in reader.lines() {
        let line = line.expect("read");
        if line.is_empty() {
            continue;
        }
        let entry: Entry = serde_json::from_str(&line).expect("json");
        let parser = match entry.tool.as_str() {
            "Bash" => &mut bash,
            "PowerShell" => &mut pwsh,
            _ => continue,
        };
        let started = Instant::now();
        let tree = parser.parse(&entry.command, None).expect("parse");
        let elapsed = started.elapsed();

        let s = stats.entry(entry.tool.clone()).or_default();
        let loud = entry.decision != "silent";
        s.total += 1;
        s.loud_total += usize::from(loud);
        s.parse_time += elapsed;
        s.max_time = s.max_time.max(elapsed);

        let root = tree.root_node();
        let Some(err) = first_error(root) else { continue };
        s.failed += 1;
        s.loud_failed += usize::from(loud);
        let kind = if err.is_missing() { format!("MISSING {}", err.kind()) } else { "ERROR".into() };
        *kinds.entry((entry.tool.clone(), kind.clone())).or_default() += 1;
        let pos = err.start_position();
        let record = json!({
            "id": entry.id,
            "tool": entry.tool,
            "project": entry.project,
            "decision": entry.decision,
            "kind": kind,
            "errors": count_errors(root),
            "line": pos.row + 1,
            "column": pos.column + 1,
            "at": snippet(&entry.command, err.start_byte(), err.end_byte()),
            "command": entry.command,
        });
        writeln!(out, "{record}").expect("write");
    }

    println!("{:<11} {:>7} {:>8} {:>7}   {:>9} {:>8} {:>7}   {:>9} {:>9}", "tool", "total", "errors", "share", "fired", "errors", "share", "avg us", "max ms");
    for (tool, s) in &stats {
        let pct = |a: usize, b: usize| if b == 0 { 0.0 } else { 100.0 * a as f64 / b as f64 };
        println!(
            "{:<11} {:>7} {:>8} {:>6.2}%   {:>9} {:>8} {:>6.2}%   {:>9.0} {:>9.2}",
            tool,
            s.total,
            s.failed,
            pct(s.failed, s.total),
            s.loud_total,
            s.loud_failed,
            pct(s.loud_failed, s.loud_total),
            s.parse_time.as_micros() as f64 / s.total.max(1) as f64,
            s.max_time.as_secs_f64() * 1000.0,
        );
    }
    println!("\nfirst bad node:");
    for ((tool, kind), n) in &kinds {
        println!("  {tool:<11} {kind:<30} {n}");
    }
}
