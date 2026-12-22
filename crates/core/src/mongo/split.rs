//! MongoDB JSON command splitter.
//!
//! Splits text on balanced top-level `{ ... }` object boundaries outside JSON strings.
//! Whitespace between objects is skipped. Any leading/trailing non-whitespace outside `{ ... }`
//! or unbalanced `{ ...` is preserved as its own [`Statement`] span so downstream parsing and
//! risk classification never silently drop unrecognized text.

use super::lex::{JsonTok, lex};
use crate::sql::split::Statement;

enum State {
    None,
    Object {
        start: usize,
        body_end: usize,
        depth: usize,
    },
    Loose {
        start: usize,
        body_end: usize,
        bracket_depth: usize,
        brace_depth: usize,
    },
}

/// Split `src` into top-level MongoDB command [`Statement`] spans.
pub fn split(src: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut state = State::None;

    for tok in lex(src) {
        match &mut state {
            State::None => match tok.kind {
                JsonTok::Whitespace => {}
                JsonTok::LBrace => {
                    state = State::Object { start: tok.start, body_end: tok.end, depth: 1 };
                }
                JsonTok::LBracket => {
                    state = State::Loose {
                        start: tok.start,
                        body_end: tok.end,
                        bracket_depth: 1,
                        brace_depth: 0,
                    };
                }
                _ => {
                    state = State::Loose {
                        start: tok.start,
                        body_end: tok.end,
                        bracket_depth: 0,
                        brace_depth: 0,
                    };
                }
            },
            State::Object { start, body_end, depth } => match tok.kind {
                JsonTok::Whitespace => {}
                JsonTok::LBrace => {
                    *depth += 1;
                    *body_end = tok.end;
                }
                JsonTok::RBrace => {
                    *depth -= 1;
                    *body_end = tok.end;
                    if *depth == 0 {
                        out.push(Statement { start: *start, body_end: tok.end, end: tok.end });
                        state = State::None;
                    }
                }
                _ => {
                    *body_end = tok.end;
                }
            },
            State::Loose { start, body_end, bracket_depth, brace_depth } => match tok.kind {
                JsonTok::Whitespace => {}
                JsonTok::LBrace if *bracket_depth == 0 && *brace_depth == 0 => {
                    out.push(Statement { start: *start, body_end: *body_end, end: *body_end });
                    state = State::Object { start: tok.start, body_end: tok.end, depth: 1 };
                }
                JsonTok::LBrace => {
                    *brace_depth += 1;
                    *body_end = tok.end;
                }
                JsonTok::RBrace => {
                    *brace_depth = brace_depth.saturating_sub(1);
                    *body_end = tok.end;
                }
                JsonTok::LBracket => {
                    *bracket_depth += 1;
                    *body_end = tok.end;
                }
                JsonTok::RBracket => {
                    *bracket_depth = bracket_depth.saturating_sub(1);
                    *body_end = tok.end;
                }
                _ => {
                    *body_end = tok.end;
                }
            },
        }
    }

    match state {
        State::None => {}
        State::Object { start, body_end, .. } | State::Loose { start, body_end, .. } => {
            out.push(Statement { start, body_end, end: body_end });
        }
    }

    out
}
