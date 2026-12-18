//! Stage 1, cold-start measurement: a minimal hook with two grammars.
//! Reads PreToolUse JSON from stdin, parses the command with the tool's grammar and exits silently.
//! Exit code 0: parsed cleanly; 1: the tree has ERROR/MISSING.

use std::io::Read;

use tree_sitter::Parser;

fn main() {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).expect("stdin");
    let input: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let command = input["tool_input"]["command"].as_str().unwrap_or_default();
    let language = match input["tool_name"].as_str() {
        Some("PowerShell") => tree_sitter_powershell::LANGUAGE,
        _ => tree_sitter_bash::LANGUAGE,
    };
    let mut parser = Parser::new();
    parser.set_language(&language.into()).expect("grammar");
    let tree = parser.parse(command, None).expect("parse");
    std::process::exit(i32::from(tree.root_node().has_error()));
}
