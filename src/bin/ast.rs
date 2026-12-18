//! Debugging: prints the tree-sitter tree for a command.
//!
//!   cargo run --bin ast -- bash|ps "command"

use tree_sitter::{Node, Parser};

fn dump(node: Node, src: &str, depth: usize, field: Option<&str>) {
    let text: String = node.utf8_text(src.as_bytes()).unwrap_or("").chars().take(60).collect();
    let name = if node.is_missing() { format!("MISSING {}", node.kind()) } else { node.kind().to_string() };
    let field = field.map(|f| format!("{f}: ")).unwrap_or_default();
    if node.is_named() || node.is_missing() || node.is_error() {
        println!("{}{field}{name}  {:?}", "  ".repeat(depth), text.replace('\n', "⏎"));
    }
    let mut cursor = node.walk();
    for (i, child) in node.children(&mut cursor).enumerate() {
        dump(child, src, depth + 1, node.field_name_for_child(i as u32));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let lang = args.get(1).map(String::as_str);
    let src = args.get(2).cloned().unwrap_or_default();
    // `@file`: command from a file, so the arguments carry no text that hooks would trip on.
    let src = match src.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).expect("read"),
        None => src,
    };
    let mut parser = Parser::new();
    let language = if lang == Some("ps") { tree_sitter_powershell::LANGUAGE } else { tree_sitter_bash::LANGUAGE };
    parser.set_language(&language.into()).expect("grammar");
    let tree = parser.parse(&src, None).expect("parse");
    dump(tree.root_node(), &src, 0, None);
}
