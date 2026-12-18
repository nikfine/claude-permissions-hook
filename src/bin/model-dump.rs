//! Stage 2: the model over the whole corpus: any panics, how many parts of each kind.
//!
//!   cargo run --release --bin model-dump [-- corpus/all.jsonl]
//!
//! Scripts are read from disk (RealFs): some files from old transcripts are already deleted.
//! Writes corpus/model-dump.jsonl (private, outside git): per command, part kinds and reasons.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use claude_permissions_hook::fs::RealFs;
use claude_permissions_hook::*;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct Entry {
    id: String,
    tool: String,
    command: String,
    cwd: String,
}

fn main() {
    let input = std::env::args().nth(1).unwrap_or_else(|| "corpus/all.jsonl".into());
    let reader = BufReader::new(File::open(&input).unwrap_or_else(|e| panic!("{input}: {e}")));
    let mut out = BufWriter::new(File::create("corpus/model-dump.jsonl").expect("corpus/model-dump.jsonl"));
    std::panic::set_hook(Box::new(|_| {}));

    let mut stats: BTreeMap<String, BTreeMap<&str, usize>> = BTreeMap::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut panics = Vec::new();
    let mut max_ms = 0.0f64;
    let started = Instant::now();
    let mut total = 0;

    for line in reader.lines() {
        let line = line.expect("read");
        if line.is_empty() {
            continue;
        }
        let e: Entry = serde_json::from_str(&line).expect("json");
        let shell = if e.tool == "PowerShell" { Shell::PowerShell } else { Shell::Bash };
        let t = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| analyze(shell, &e.command, &e.cwd, &RealFs)));
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        if ms > 20.0 {
            println!("slow: {} {ms:.1} ms, {} bytes", e.id, e.command.len());
        }
        max_ms = max_ms.max(ms);
        total += 1;
        let s = stats.entry(e.tool.clone()).or_default();
        *s.entry("commands").or_default() += 1;
        let a = match result {
            Ok(a) => a,
            Err(p) => {
                let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                *s.entry("panics").or_default() += 1;
                panics.push((e.id.clone(), msg));
                continue;
            }
        };
        let mut kinds = Vec::new();
        let mut why = Vec::new();
        for p in &a.parts {
            let (kind, reason) = match &p.kind {
                PartKind::Command(_) => ("command", None),
                PartKind::Dynamic { reason } => ("dynamic", Some(reason.clone())),
                PartKind::Unparsed { .. } => ("unparsed", Some("unparsed".to_string())),
                PartKind::UnknownFlag { wrapper, flag } => ("flag", Some(format!("unknown flag of {wrapper}: {flag}"))),
                PartKind::ScriptUnreadable { reason, .. } => ("script", Some(format!("script: {reason}"))),
            };
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
            if let Some(r) = reason {
                // Reasons without specifics, for grouping.
                let short: String = r.split(':').next().unwrap_or(&r).chars().take(60).collect();
                *reasons.entry(format!("{}: {short}", e.tool)).or_default() += 1;
                why.push(r);
            }
        }
        for k in &kinds {
            if *k != "command" {
                *s.entry(k).or_default() += 1;
            }
        }
        *s.entry("parts").or_default() += a.parts.len();
        if a.segments.len() > 1 {
            *s.entry("compound").or_default() += 1;
        }
        writeln!(out, "{}", json!({ "id": e.id, "tool": e.tool, "kinds": kinds, "why": why, "segments": a.segments.len(), "parts": a.parts.len() })).expect("write");
    }

    println!("commands: {total}, {:.1} s, max {max_ms:.1} ms per command\n", started.elapsed().as_secs_f64());
    for (tool, s) in &stats {
        println!("{tool}:");
        for (k, v) in s {
            println!("  {k:<12} {v}");
        }
    }
    println!("\nreasons (commands with a part of this kind):");
    let mut sorted: Vec<_> = reasons.into_iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1));
    for (r, n) in sorted.iter().take(30) {
        println!("  {n:>5}  {r}");
    }
    if !panics.is_empty() {
        println!("\npanics: {}", panics.len());
        for (id, msg) in panics.iter().take(10) {
            println!("  {id}: {msg}");
        }
    }
}
