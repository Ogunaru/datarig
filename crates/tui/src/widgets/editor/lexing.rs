//! Lexing only what is needed: the lexer's state cached at each line start, the text of a run
//! of lines from where lexing can start, and the statement or completion segment around the
//! cursor found in a region of lines around it.

use super::Editor;
use datarig_core::sql::dialect::Language;
use datarig_core::sql::lexer::{LexState, Tok, Token, lex_from};
use datarig_core::sql::split::{Statement, runs_from, runs_need_whole_text, split_from, statement_at};

/// The lexer's state at the start of a line: between tokens, or inside a token that spans
/// lines (a block comment, a string, a dollar body, a quoted identifier) that starts at `line`,
/// `byte`, where lexing can start again. Either way with what the lexer knows there
/// ([`LexState`]: a MySQL client `DELIMITER` above it, a statement begun, an executable
/// comment open), which lexing from there starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineState {
    Normal(LexState),
    Inside { line: usize, byte: usize, state: LexState },
}

/// Lines around the cursor searched first for the `;` around it.
pub(super) const REGION_LINES: usize = 64;

/// Map MongoDB JSON command tokens onto the editor's token kinds so highlighting, bracket
/// matching, auto-pairing and token-boundary checks work without an editor-specific token enum.
fn lex_mongo(text: &str) -> Vec<Token> {
    use datarig_core::mongo::lex::{JsonTok, lex};
    lex(text)
        .into_iter()
        .map(|t| {
            let kind = match t.kind {
                JsonTok::Whitespace => Tok::Whitespace,
                JsonTok::Key => Tok::QuotedIdent,
                JsonTok::Operator | JsonTok::Bool | JsonTok::Null => Tok::Keyword,
                JsonTok::Str => Tok::Str,
                JsonTok::Number => Tok::Number,
                JsonTok::LBrace | JsonTok::LBracket => Tok::LParen,
                JsonTok::RBrace | JsonTok::RBracket => Tok::RParen,
                JsonTok::Colon => Tok::Op,
                JsonTok::Comma => Tok::Comma,
                JsonTok::Invalid => Tok::Ident,
            };
            Token { kind, start: t.start, end: t.end }
        })
        .collect()
}

impl Editor {
    /// Where lexing can start for line `r`: its start, or the start of the token that spans
    /// into it, and the lexer's state there (from the cached line states;
    /// [`Editor::ensure_states`] first).
    pub(super) fn restart_of(&self, r: usize) -> (usize, usize, LexState) {
        match self.states.get(r) {
            Some(LineState::Inside { line, byte, state }) => (*line, *byte, *state),
            Some(LineState::Normal(state)) => (r, 0, *state),
            None => (r, 0, LexState::default()),
        }
    }

    /// The tokens of `text`, which starts where the lexer's state is `state`, in the editor's
    /// language.
    pub(super) fn lex(&self, text: &str, state: LexState) -> Vec<Token> {
        match self.lang {
            Language::Sql(dialect) => lex_from(text, dialect, state),
            Language::Mongo => lex_mongo(text),
        }
    }

    /// Make the lexer states of lines `..=upto` current, lexing from the last current one.
    pub(super) fn ensure_states(&mut self, upto: usize) {
        let upto = upto.min(self.lines.len() - 1);
        if self.valid == 0 {
            self.states.clear();
            self.states.push(LineState::Normal(LexState::default()));
            self.valid = 1;
        }
        if self.valid > upto {
            return;
        }
        let from = self.valid - 1;
        let Some(dialect) = self.lang.sql_dialect() else {
            self.states.truncate(from + 1);
            self.states.resize(upto + 1, LineState::Normal(LexState::default()));
            self.valid = upto + 1;
            return;
        };
        let (base_line, base_byte, base_state) = self.restart_of(from);
        let mut region = String::from(&self.lines[base_line][base_byte..]);
        // Where each line after `base_line` starts in `region`.
        let mut starts = Vec::with_capacity(upto - base_line);
        // One line more than asked for (when there is one): a token that spans into line `upto`
        // must not end where the region ends.
        let end = (upto + 1).min(self.lines.len() - 1);
        for r in base_line + 1..=end {
            region.push('\n');
            starts.push((r, region.len()));
            region.push_str(&self.lines[r]);
        }
        let toks = lex_from(&region, dialect, base_state);
        // The region's line starts back to (line, byte).
        let line_of = |off: usize| -> (usize, usize) {
            match starts.binary_search_by(|(_, s)| s.cmp(&off)) {
                Ok(i) => (starts[i].0, 0),
                Err(0) => (base_line, base_byte + off),
                Err(i) => (starts[i - 1].0, off - starts[i - 1].1),
            }
        };
        self.states.truncate(from + 1);
        let mut ti = 0;
        // The lexer's state at the start of `toks[ti]`.
        let mut lexed = base_state;
        for &(r, at) in &starts {
            if r > upto {
                break;
            }
            while ti < toks.len() && toks[ti].end <= at {
                lexed = lexed.after(&toks[ti], &region, dialect);
                ti += 1;
            }
            if r <= from {
                continue;
            }
            // A token that spans the line break (but blanks, which may start anywhere) is
            // lexed again from its start.
            let state = match toks.get(ti) {
                Some(t) if t.start < at && t.kind != Tok::Whitespace => {
                    let (line, byte) = line_of(t.start);
                    LineState::Inside { line, byte, state: lexed }
                }
                // Between tokens at the line's start (a blank may run on past it).
                _ => LineState::Normal(LexState { line_start: true, ..lexed }),
            };
            self.states.push(state);
        }
        self.valid = upto + 1;
    }

    /// The text of lines `first..last` from where lexing can start for `first`, the byte
    /// offset in the whole text where it starts, and the lexer's state there.
    pub(super) fn region_text(&mut self, first: usize, last: usize) -> (usize, String, LexState) {
        let first = first.min(self.lines.len() - 1);
        let last = last.clamp(first + 1, self.lines.len());
        self.ensure_states(last - 1);
        let (line, byte, state) = self.restart_of(first);
        let base = self.line_start(line) + byte;
        let mut region = String::from(&self.lines[line][byte..]);
        for l in &self.lines[line + 1..last] {
            region.push('\n');
            region.push_str(l);
        }
        (base, region, state)
    }

    /// The lexer's state at byte `off` of the text, a place between tokens (where a selection
    /// starts): what lexing a text that starts there starts with.
    pub(super) fn state_at(&mut self, off: usize) -> LexState {
        let row = self.pos_bytes(off).0;
        let (base, region, mut state) = self.region_text(row, row + 1);
        let Some(dialect) = self.lang.sql_dialect() else { return state };
        for t in lex_from(&region, dialect, state).iter().take_while(|t| base + t.end <= off) {
            state = state.after(t, &region, dialect);
        }
        state
    }

    /// Lines `row - k ..= row + k` from where lexing can start: where they start in the text,
    /// the text, the lexer's state there, its tokens, the cursor in it and whether they reach
    /// the end of the text.
    fn region_around(&mut self, k: usize) -> (usize, String, LexState, Vec<Token>, usize, bool) {
        let cursor = self.offset();
        let n = self.lines.len();
        let first = self.row.saturating_sub(k);
        let last = (self.row + k + 1).min(n);
        let (base, region, state) = self.region_text(first, last);
        let toks = self.lex(&region, state);
        (base, region, state, toks, cursor - base, last == n)
    }

    /// What a run of the whole text sends ([`runs_from`] or MongoDB command splitting), in a
    /// language whose units are found only in the whole text ([`runs_need_whole_text`]: SQL
    /// Server's `GO` batches, or MongoDB balanced top-level `{...}` documents), worked out once
    /// per version of the text.
    pub(super) fn whole_runs(&mut self) -> &[Statement] {
        if self.whole_runs.as_ref().is_none_or(|(v, _)| *v != self.version) {
            let runs = match self.lang {
                Language::Sql(d) => runs_from(&self.text(), d, LexState::default()),
                Language::Mongo => datarig_core::mongo::split::split(&self.text()),
            };
            self.whole_runs = Some((self.version, runs));
        }
        self.whole_runs.as_ref().map_or(&[], |(_, r)| r)
    }

    /// The statement under the cursor as [`statement_at`] finds it in the split whole text: its
    /// byte range in the text (to the end of its `;`) and its body. Found in lines around the
    /// cursor, taking more lines until the answer cannot depend on text outside them. In SQL
    /// Server text, the `GO` batch under the cursor ([`Editor::whole_runs`]): a variable lives
    /// for its batch. In MongoDB text, the balanced top-level `{...}` command under the cursor.
    pub fn current_statement(&mut self) -> Option<(usize, usize, String)> {
        let dialect = match self.lang {
            Language::Sql(d) => d,
            Language::Mongo => {
                let c = self.offset();
                let runs = self.whole_runs();
                let st = runs[statement_at(runs, c)?];
                let body = self.slice(self.pos_bytes(st.start), self.pos_bytes(st.end));
                return Some((st.start, st.end, body));
            }
        };
        if runs_need_whole_text(dialect) {
            let c = self.offset();
            let runs = self.whole_runs();
            let st = runs[statement_at(runs, c)?];
            let body = self.slice(self.pos_bytes(st.start), self.pos_bytes(st.end));
            return Some((st.start, st.end, body));
        }
        let mut k = self.region.max(1);
        loop {
            let (base, region, state, toks, c, to_end) = self.region_around(k);
            // The statement the cursor is in must end in the region (at a terminator the cursor
            // is not past; it may be inside one of more than one character).
            if to_end || toks.iter().any(|t| t.ends_statement() && t.end > c) {
                let stmts: Vec<Statement> = split_from(&region, dialect, state);
                // A statement before the region's first `;` may have started before the region.
                let whole_from =
                    if base == 0 { 0 } else { toks.iter().find(|t| t.ends_statement()).map_or(usize::MAX, |t| t.end) };
                // Right after that `;`, the cursor is in the statement it ends, when there is one.
                let ends_before = base != 0 && c == whole_from;
                match statement_at(&stmts, c) {
                    Some(i) if stmts[i].start >= whole_from && !ends_before => {
                        let st = stmts[i];
                        return Some((base + st.start, base + st.end, st.body(&region).to_string()));
                    }
                    None if base == 0 => return None,
                    _ => {}
                }
            }
            k = k.saturating_mul(4);
        }
    }

    /// Text around the cursor for completion: where it starts in the whole text, the text, the
    /// lexer's state where it starts and the cursor in it. It holds the `;`-delimited segment
    /// around the cursor whole (a `;` before the cursor or the start of the text, one after it
    /// or the end of the text; in MySQL the terminator in effect, or a client command line).
    pub fn completion_context(&mut self) -> (usize, String, LexState, usize) {
        let mut k = self.region.max(1);
        loop {
            let (base, region, state, toks, c, to_end) = self.region_around(k);
            // A terminator wholly before the cursor, and one it is not past.
            let before = base == 0 || toks.iter().any(|t| t.ends_statement() && t.end <= c);
            let after = to_end || toks.iter().any(|t| t.ends_statement() && t.end > c);
            if before && after {
                return (base, region, state, c);
            }
            k = k.saturating_mul(4);
        }
    }

    /// The identifier characters right before the cursor (on its line).
    pub fn ident_before_cursor(&self) -> &str {
        let line = &self.lines[self.row];
        let b = self.byte_at(self.row, self.col);
        let start = line[..b].char_indices().rev().take_while(|(_, c)| c.is_alphanumeric() || *c == '_').last();
        start.map_or("", |(i, _)| &line[i..b])
    }
}

#[cfg(test)]
mod tests;
