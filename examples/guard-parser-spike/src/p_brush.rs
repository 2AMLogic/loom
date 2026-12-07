//! brush-parser backend. Two-level, like the shell: the program parser yields
//! words as raw text; `word::parse` splits a word into pieces, and a command
//! substitution piece is raw text parsed again as a program.

use crate::extract::{cd_operand, is_write_op, norm, Extract, SHELLS};
use brush_parser::ast::{self, Command, CommandPrefixOrSuffixItem as Item, CompoundCommand as CC};
use brush_parser::word::{self, WordPiece};
use brush_parser::ParserOptions;

pub fn parse(src: &str) -> Result<ast::Program, String> {
    let opts = ParserOptions::default();
    let mut p = brush_parser::Parser::new(std::io::Cursor::new(src.as_bytes()), &opts);
    p.parse_program().map_err(|e| e.to_string())
}

/// Parse and extract. `Err` only when the top-level program does not parse;
/// a nested substitution that fails is counted in `nested_errors`.
pub fn extract(src: &str) -> Result<(Extract, usize), String> {
    let prog = parse(src)?;
    let mut w = Walker {
        ex: Extract {
            writes: Some(vec![]),
            heredocs: Some(vec![]),
            ..Default::default()
        },
        nested_errors: 0,
        opts: ParserOptions::default(),
        depth: 0,
    };
    w.program(&prog);
    Ok((w.ex, w.nested_errors))
}

struct Walker {
    ex: Extract,
    nested_errors: usize,
    opts: ParserOptions,
    depth: usize,
}

impl Walker {
    fn program(&mut self, p: &ast::Program) {
        for cc in &p.complete_commands {
            self.list(cc);
        }
    }

    fn nested(&mut self, src: &str) {
        if self.depth > 16 {
            self.nested_errors += 1;
            return;
        }
        match parse(src) {
            Ok(p) => {
                self.depth += 1;
                self.program(&p);
                self.depth -= 1;
            }
            Err(_) => self.nested_errors += 1,
        }
    }

    fn list(&mut self, l: &ast::CompoundList) {
        for item in &l.0 {
            self.and_or(&item.0);
        }
    }

    fn and_or(&mut self, a: &ast::AndOrList) {
        self.pipeline(&a.first);
        for x in &a.additional {
            match x {
                ast::AndOr::And(p) | ast::AndOr::Or(p) => self.pipeline(p),
            }
        }
    }

    fn pipeline(&mut self, p: &ast::Pipeline) {
        for c in &p.seq {
            self.command(c);
        }
    }

    fn command(&mut self, c: &Command) {
        match c {
            Command::Simple(s) => self.simple(s),
            Command::Compound(cc, redirs) => {
                self.compound(cc);
                if let Some(r) = redirs {
                    for io in &r.0 {
                        self.redirect(io, false);
                    }
                }
            }
            Command::Function(f) => {
                self.compound(&f.body.0);
                if let Some(r) = &f.body.1 {
                    for io in &r.0 {
                        self.redirect(io, false);
                    }
                }
            }
        }
    }

    fn compound(&mut self, cc: &CC) {
        match cc {
            CC::Arithmetic(_) | CC::ExtendedTest(_) => {}
            CC::ArithmeticForClause(f) => self.list(&f.body.list),
            CC::BraceGroup(b) => self.list(&b.list),
            CC::Subshell(s) => self.list(&s.list),
            CC::ForClause(f) => {
                for v in f.values.iter().flatten() {
                    self.word(&v.value);
                }
                self.list(&f.body.list);
            }
            CC::CaseClause(c) => {
                self.word(&c.value.value);
                for item in &c.cases {
                    if let Some(l) = &item.cmd {
                        self.list(l);
                    }
                }
            }
            CC::IfClause(i) => {
                self.list(&i.condition);
                self.list(&i.then);
                for e in i.elses.iter().flatten() {
                    if let Some(c) = &e.condition {
                        self.list(c);
                    }
                    self.list(&e.body);
                }
            }
            CC::WhileClause(w) | CC::UntilClause(w) => {
                self.list(&w.0);
                self.list(&w.1.list);
            }
            CC::Coprocess(c) => self.command(&c.body),
        }
    }

    fn simple(&mut self, s: &ast::SimpleCommand) {
        let name = s.word_or_name.as_ref().map(|w| norm(&w.value));
        let shell_fed = name.as_deref().is_some_and(|n| SHELLS.contains(&n));
        let mut args: Vec<&str> = Vec::new();
        let items = s
            .prefix
            .iter()
            .flat_map(|p| p.0.iter())
            .chain(s.suffix.iter().flat_map(|p| p.0.iter()));
        if let Some(n) = &name {
            self.ex.names.push(n.clone());
        }
        if let Some(w) = &s.word_or_name {
            self.word(&w.value);
        }
        for it in items {
            match it {
                Item::Word(w) => {
                    args.push(&w.value);
                    self.word(&w.value);
                }
                Item::AssignmentWord(_, w) => self.word(&w.value),
                Item::IoRedirect(io) => self.redirect(io, shell_fed),
                Item::ProcessSubstitution(_, sub) => self.list(&sub.list),
            }
        }
        if matches!(name.as_deref(), Some("cd" | "pushd")) {
            if let Some(d) = cd_operand(args.iter().copied()) {
                self.ex.cds.push(d);
            }
        }
    }

    fn redirect(&mut self, io: &ast::IoRedirect, shell_fed: bool) {
        use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T, IoRedirect as R};
        match io {
            R::File(_, kind, target) => {
                let op = kind.to_string();
                match target {
                    T::Filename(w) | T::Duplicate(w) => {
                        let is_fd = w.value.chars().all(|c| c.is_ascii_digit()) || w.value == "-";
                        if is_write_op(&op) && !(matches!(kind, K::DuplicateOutput) && is_fd) {
                            self.ex.writes.as_mut().unwrap().push(norm(&w.value));
                        }
                        self.word(&w.value);
                    }
                    T::Fd(_) => {}
                    T::ProcessSubstitution(_, sub) => self.list(&sub.list),
                }
            }
            R::OutputAndError(w, _) => {
                self.ex.writes.as_mut().unwrap().push(norm(&w.value));
                self.word(&w.value);
            }
            R::HereString(_, w) => self.word(&w.value),
            R::HereDocument(_, h) => {
                self.ex
                    .heredocs
                    .as_mut()
                    .unwrap()
                    .push((norm(&h.here_end.value), !h.requires_expansion));
                if shell_fed {
                    self.nested(&h.doc.value);
                } else if h.requires_expansion {
                    match word::parse_heredoc(&h.doc.value, &self.opts) {
                        Ok(pieces) => self.pieces(&pieces),
                        Err(_) => self.nested_errors += 1,
                    }
                }
            }
        }
    }

    fn word(&mut self, w: &str) {
        if !w.contains(['$', '`', '<', '>']) {
            return;
        }
        match word::parse(w, &self.opts) {
            Ok(pieces) => self.pieces(&pieces),
            Err(_) => self.nested_errors += 1,
        }
    }

    fn pieces(&mut self, pieces: &[word::WordPieceWithSource]) {
        for p in pieces {
            match &p.piece {
                WordPiece::CommandSubstitution(s) | WordPiece::BackquotedCommandSubstitution(s) => {
                    let s = s.clone();
                    self.nested(&s);
                }
                WordPiece::DoubleQuotedSequence(v) | WordPiece::GettextDoubleQuotedSequence(v) => {
                    self.pieces(v)
                }
                // `${X:-$(cmd)}` and friends keep the operand as a raw string.
                WordPiece::ParameterExpansion(pe) => {
                    use word::ParameterExpr as PE;
                    let inner = match pe {
                        PE::UseDefaultValues {
                            default_value: v, ..
                        }
                        | PE::AssignDefaultValues {
                            default_value: v, ..
                        }
                        | PE::UseAlternativeValue {
                            alternative_value: v,
                            ..
                        }
                        | PE::IndicateErrorIfNullOrUnset {
                            error_message: v, ..
                        } => v.clone(),
                        _ => None,
                    };
                    if let Some(v) = inner {
                        self.word(&v);
                    }
                }
                _ => {}
            }
        }
    }
}
