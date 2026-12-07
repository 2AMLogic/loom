#!/usr/bin/env bash
# Release-build loom-daemon three times in a throwaway worktree: as on main,
# with brush-parser linked and reachable, with tree-sitter-bash linked and
# reachable. Prints the binary sizes and the incremental rebuild times.
# usage: measure-daemon-delta.sh <worktree> <target-dir>
set -euo pipefail
wt="$1"
export CARGO_TARGET_DIR="$2"
cd "$wt"
now() { python3 -c 'import time; print(time.time())'; }
bin="$CARGO_TARGET_DIR/release/loom-daemon"

build() {
    local label="$1" s e
    s=$(now)
    cargo build -q --release -p loom-daemon
    e=$(now)
    cp "$bin" "$CARGO_TARGET_DIR/loom-daemon-$label"
    strip "$CARGO_TARGET_DIR/loom-daemon-$label"
    printf '| %s | %.0f | %s | %s |\n' "$label" "$(python3 -c "print($e-$s)")" \
        "$(stat -f %z "$bin" 2>/dev/null || stat -c %s "$bin")" \
        "$(stat -f %z "$CARGO_TARGET_DIR/loom-daemon-$label" 2>/dev/null || stat -c %s "$CARGO_TARGET_DIR/loom-daemon-$label")"
}

printf '| variant | build s | binary bytes | stripped bytes |\n|---|---|---|---|\n'
git checkout -q -- loom-daemon/Cargo.toml loom-daemon/src/main.rs
build main

# brush-parser: parse a program and its words, as the guard would.
sed -i.bak 's/^\[dependencies\]$/[dependencies]\nbrush-parser = "0.5"/' loom-daemon/Cargo.toml
sed -i.bak 's/^async fn main() {$/async fn main() {\n    if let Some(s) = std::env::var_os("LOOM_SPIKE_PARSE") { let o = brush_parser::ParserOptions::default(); let p = brush_parser::Parser::new(std::io::Cursor::new(s.to_string_lossy().into_owned().into_bytes()), \&o).parse_program(); println!("{:?}", p.map(|p| p.complete_commands.len())); println!("{:?}", brush_parser::word::parse(\&s.to_string_lossy(), \&o).map(|v| v.len())); }/' loom-daemon/src/main.rs
build brush
git checkout -q -- loom-daemon/Cargo.toml loom-daemon/src/main.rs

sed -i.bak 's/^\[dependencies\]$/[dependencies]\ntree-sitter = "0.27"\ntree-sitter-bash = "0.25"/' loom-daemon/Cargo.toml
sed -i.bak 's/^async fn main() {$/async fn main() {\n    if let Some(s) = std::env::var_os("LOOM_SPIKE_PARSE") { let mut p = tree_sitter::Parser::new(); p.set_language(\&tree_sitter_bash::LANGUAGE.into()).unwrap(); let t = p.parse(s.to_string_lossy().as_bytes(), None).unwrap(); println!("{}", t.root_node().to_sexp()); }/' loom-daemon/src/main.rs
build tree-sitter
git checkout -q -- loom-daemon/Cargo.toml loom-daemon/src/main.rs Cargo.lock
rm -f loom-daemon/Cargo.toml.bak loom-daemon/src/main.rs.bak
