//! "No parser crate": the hand-written lexer loom-daemon already ships for the
//! cargo target-dir guard (`loom-daemon/src/cargo_target_guard/lex.rs`, copied
//! verbatim into `lex_seed.rs` with `pub(super)` widened to `pub`). It never
//! fails; it drops redirect targets and heredoc bodies by design, and keeps
//! `$( )` / backtick spans as opaque words.

use crate::extract::{cd_operand, Extract};
use crate::lex_seed::simple_commands;

pub fn extract(src: &str) -> Result<(Extract, usize), String> {
    let mut ex = Extract::default();
    for words in simple_commands(src) {
        let mut it = words.iter().skip_while(|w| is_assignment(&w.text));
        let Some(name) = it.next() else { continue };
        if name.text == "cd" || name.text == "pushd" {
            if let Some(d) = cd_operand(it.map(|w| w.text.as_str())) {
                ex.cds.push(d);
            }
        }
        ex.names.push(name.text.clone());
    }
    Ok((ex, 0))
}

fn is_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}
