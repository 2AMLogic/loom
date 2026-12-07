//! tree-sitter + tree-sitter-bash backend. One concrete syntax tree, nested
//! substitutions included; errors are ERROR / MISSING nodes, never a failed
//! parse, so "parse success" here means `!root.has_error()`.

use crate::extract::{cd_operand, is_write_op, norm, Extract, SHELLS};
use std::cell::RefCell;
use tree_sitter::{Node, Parser};

thread_local! {
    static PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        p.set_language(&tree_sitter_bash::LANGUAGE.into()).expect("bash grammar");
        p
    });
}

pub fn parse(src: &str) -> Option<tree_sitter::Tree> {
    PARSER.with(|p| p.borrow_mut().parse(src, None))
}

/// `Err` when the tree carries an ERROR or MISSING node.
pub fn extract(src: &str) -> Result<(Extract, usize), String> {
    let tree = parse(src).ok_or("no tree")?;
    let root = tree.root_node();
    let mut ex = Extract {
        writes: Some(vec![]),
        heredocs: Some(vec![]),
        ..Default::default()
    };
    let mut nested_errors = 0;
    walk(root, src.as_bytes(), &mut ex, &mut nested_errors, 0);
    if root.has_error() {
        return Err(first_error(root).unwrap_or_default());
    }
    Ok((ex, nested_errors))
}

fn first_error(n: Node) -> Option<String> {
    if n.is_error() || n.is_missing() {
        return Some(format!("{} at {}", n.kind(), n.start_position()));
    }
    let mut c = n.walk();
    for ch in n.children(&mut c) {
        if ch.has_error() {
            return first_error(ch);
        }
    }
    None
}

fn text<'a>(n: Node, src: &'a [u8]) -> &'a str {
    n.utf8_text(src).unwrap_or("")
}

fn command_name(n: Node, src: &[u8]) -> Option<String> {
    n.child_by_field_name("name").map(|c| norm(text(c, src)))
}

fn walk(n: Node, src: &[u8], ex: &mut Extract, errs: &mut usize, depth: usize) {
    match n.kind() {
        "command" => {
            if let Some(name) = command_name(n, src) {
                if name == "cd" || name == "pushd" {
                    let mut c = n.walk();
                    let args: Vec<&str> = n
                        .children_by_field_name("argument", &mut c)
                        .map(|a| text(a, src))
                        .collect();
                    if let Some(d) = cd_operand(args) {
                        ex.cds.push(d);
                    }
                }
                ex.names.push(name);
            }
        }
        // export / declare / local / readonly / typeset
        "declaration_command" => {
            if let Some(kw) = n.child(0) {
                ex.names.push(text(kw, src).to_string());
            }
        }
        "file_redirect" => {
            let mut op = String::new();
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                if !ch.is_named() {
                    op.push_str(ch.kind());
                }
            }
            if let Some(dest) = n.child_by_field_name("destination") {
                let d = text(dest, src);
                let is_fd = d.chars().all(|c| c.is_ascii_digit()) || d == "-";
                let procsub = dest.kind() == "process_substitution";
                if is_write_op(&op) && !(op == ">&" && is_fd) && !procsub {
                    ex.writes.as_mut().unwrap().push(norm(d));
                }
            }
        }
        "redirected_statement" => {
            // A heredoc fed to a shell: its body is a script of its own.
            let shell_fed = n
                .child_by_field_name("body")
                .filter(|b| b.kind() == "command")
                .and_then(|b| command_name(b, src))
                .is_some_and(|nm| SHELLS.contains(&nm.as_str()));
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                if ch.kind() == "heredoc_redirect" {
                    heredoc(ch, src, ex, errs, depth, shell_fed);
                } else {
                    walk(ch, src, ex, errs, depth);
                }
            }
            return;
        }
        "heredoc_redirect" => {
            heredoc(n, src, ex, errs, depth, false);
            return;
        }
        _ => {}
    }
    let mut c = n.walk();
    for ch in n.children(&mut c) {
        walk(ch, src, ex, errs, depth);
    }
}

fn heredoc(n: Node, src: &[u8], ex: &mut Extract, errs: &mut usize, depth: usize, shell_fed: bool) {
    let mut c = n.walk();
    for ch in n.children(&mut c) {
        match ch.kind() {
            "heredoc_start" => {
                let raw = text(ch, src);
                let quoted = raw.contains(['\'', '"', '\\']);
                ex.heredocs
                    .as_mut()
                    .unwrap()
                    .push((norm(raw).replace('\\', ""), quoted));
            }
            "heredoc_body" if shell_fed => {
                if depth > 16 {
                    *errs += 1;
                    continue;
                }
                let body = text(ch, src).to_string();
                match parse(&body) {
                    Some(t) => {
                        if t.root_node().has_error() {
                            *errs += 1;
                        }
                        walk(t.root_node(), body.as_bytes(), ex, errs, depth + 1);
                    }
                    None => *errs += 1,
                }
            }
            _ => walk(ch, src, ex, errs, depth),
        }
    }
}
