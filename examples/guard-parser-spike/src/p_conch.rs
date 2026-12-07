//! conch-parser backend: parse only. Its AST is generic over a builder and
//! the crate has had no release since 2019-05; an extractor was not written
//! (the probes are scored "not checked" for it).

use conch_parser::lexer::Lexer;
use conch_parser::parse::DefaultParser;

pub fn parse(src: &str) -> Result<usize, String> {
    let parser = DefaultParser::new(Lexer::new(src.chars()));
    let mut n = 0;
    for cmd in parser {
        cmd.map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}
