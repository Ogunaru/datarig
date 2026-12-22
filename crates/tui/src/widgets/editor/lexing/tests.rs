use super::*;
use datarig_core::sql::dialect::{Dialect, DollarQuotes, Language, MySqlMode};
use datarig_core::sql::lexer::{Tok, lex, lex_in};
use datarig_core::sql::split::{segment_at_in, split, split_in, statement_at};

/// A small deterministic random source (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// SQL-ish text with `;` inside strings, comments, dollar bodies and quoted identifiers, and
/// tokens that span lines.
fn sqlish(rng: &mut Rng, pieces: usize) -> String {
    const P: &[&str] = &[
        "SELECT 1",
        ";",
        ";",
        " ",
        "\n",
        "\n\n",
        "'a;\nb'",
        "$$x;\ny$$",
        "$t$ ; $$ \n $t$",
        "/* c; /* nested; */ \n */",
        "-- d;\n",
        "\"q;\n\"",
        "E'\\';'",
        "x.y",
        "f(",
        ")",
        "BEGIN",
        "'unterminated",
        "/* open",
        "\n;",
        ";SELECT 2",
    ];
    (0..pieces).map(|_| P[rng.below(P.len())]).collect()
}

/// The lexer state at every line start, from a lex of the whole text.
fn states_of(text: &str) -> Vec<LineState> {
    let toks = lex(text);
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let pos = |off: usize| {
        let line = starts.partition_point(|s| *s <= off) - 1;
        (line, off - starts[line])
    };
    starts
        .iter()
        .map(|&p| match toks.iter().find(|t| t.start < p && p < t.end) {
            Some(t) if matches!(t.kind, Tok::BlockComment | Tok::Str | Tok::Dollar | Tok::QuotedIdent) => {
                let (line, byte) = pos(t.start);
                LineState::Inside { line, byte, state: LexState::default() }
            }
            _ => LineState::Normal(LexState::default()),
        })
        .collect()
}

/// The token kind of every byte of `text`.
fn kinds(text: &str) -> Vec<Tok> {
    let mut out = vec![Tok::Whitespace; text.len()];
    for t in lex(text) {
        for k in &mut out[t.start..t.end] {
            *k = t.kind;
        }
    }
    out
}

#[test]
fn line_states_and_screen_tokens_match_a_whole_lex_after_edits() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..300 {
        let n = 5 + rng.below(40);
        let text = sqlish(&mut rng, n);
        let mut e = Editor::new(&text);
        // Cache states a few lines at a time (as scrolling does), then edit somewhere and check
        // again.
        for upto in (0..e.lines.len()).step_by(1 + rng.below(3)) {
            e.ensure_states(upto);
        }
        assert_eq!(e.states[..e.valid], states_of(&text)[..e.valid], "round {round}: {text:?}");
        for _ in 0..3 {
            let len = e.len_bytes();
            let mut a = rng.below(len + 1);
            let mut b = (a + rng.below(8)).min(len);
            let t = e.text();
            while !t.is_char_boundary(a) {
                a -= 1;
            }
            while !t.is_char_boundary(b) {
                b += 1;
            }
            let n = rng.below(3);
            let ins = sqlish(&mut rng, n);
            e.replace_range(a, b, &ins);
            let t = e.text();
            assert_eq!(e.len_bytes(), t.len());
            let want = states_of(&t);
            e.ensure_states(usize::MAX);
            assert_eq!(e.states[..e.valid], want[..], "round {round}: {t:?}");
            // The tokens of any run of lines, lexed from its restart point, are the whole
            // text's tokens there.
            let first = rng.below(e.lines.len());
            let last = first + 1 + rng.below(4);
            let (base, region, state) = e.region_text(first, last);
            assert_eq!(state, LexState::default());
            let (whole, part) = (kinds(&t), kinds(&region));
            let from = e.line_start(first) - base;
            assert_eq!(
                part[from..],
                whole[base + from..base + part.len()],
                "round {round}: {t:?} lines {first}..{last}"
            );
        }
    }
}

#[test]
fn the_statement_under_the_cursor_is_the_one_in_the_whole_text() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for round in 0..200 {
        let n = 10 + rng.below(60);
        let text = sqlish(&mut rng, n);
        let mut e = Editor::new(&text);
        // Search one to three lines around the cursor first, so the region has to grow.
        e.region = 1 + rng.below(3);
        let stmts = split(&text);
        for row in 0..e.lines.len() {
            for col in 0..=e.gcount(row) {
                e.row = row;
                e.col = col;
                let off = e.offset();
                let want =
                    statement_at(&stmts, off).map(|i| (stmts[i].start, stmts[i].end, stmts[i].body(&text).to_string()));
                assert_eq!(e.current_statement(), want, "round {round}: {text:?} at {off}");
                let (base, region, _, c) = e.completion_context();
                let (a, b) = datarig_core::sql::split::segment_at(&region, c);
                assert_eq!(
                    (base + a, base + b),
                    datarig_core::sql::split::segment_at(&text, off),
                    "round {round}: {text:?} at {off}"
                );
            }
        }
    }
}

/// Setting the language the editor already has keeps the cached line states; read again from
/// the start, as a new language reads them, they are the whole text's states.
#[test]
fn set_language_keeps_the_states_of_the_same_language() {
    use datarig_core::sql::dialect::{Dialect, Language};
    let text = "SELECT 'a;\nb';\n/* c\nd */ SELECT $$x\ny$$;\nSELECT \"q\nr\";";
    let mut e = Editor::new(text);
    assert_eq!(e.language(), Language::Sql(Dialect::Postgres));
    e.ensure_states(usize::MAX);
    let (valid, version) = (e.valid, e.version());
    e.set_language(Language::Sql(Dialect::Postgres));
    assert_eq!(e.language(), Language::Sql(Dialect::Postgres));
    assert_eq!(e.valid, valid, "the same language: the cache stays");
    assert_eq!(e.version(), version, "and so does the text's version");
    e.valid = 0;
    e.ensure_states(usize::MAX);
    assert_eq!(e.states[..e.valid], states_of(text)[..]);
}

/// Right after a `;` that starts its line, below lines that do not reach the statement it ends,
/// the cursor is in that statement, as in the whole text (not in the one after it). The first
/// texts are that case; the last ones (nothing before the `;`, or the next statement on another
/// line) were right before and must stay so.
#[test]
fn right_after_a_semicolon_that_starts_its_line_is_the_statement_it_ends() {
    for text in [
        "select 1\n\n;select 2",
        "select 1\n-- c\n;select 2",
        "select 1;\n\n;select 2",
        "select 1\n\n\n\n\n\n;\nselect 2",
        "\n\n;select 2",
    ] {
        let mut e = Editor::new(text);
        e.region = 1;
        let off = text.find("\n;").expect("a ; starting a line") + 2;
        e.row = text[..off].matches('\n').count();
        e.col = 1;
        assert_eq!(e.offset(), off);
        let stmts = split(text);
        let want = statement_at(&stmts, off).map(|i| (stmts[i].start, stmts[i].end, stmts[i].body(text).to_string()));
        assert_eq!(e.current_statement(), want, "{text:?}");
    }
}

const MYSQL: Dialect = Dialect::MySql(MySqlMode {
    ansi_quotes: false,
    no_backslash_escapes: false,
    dollar_quotes: DollarQuotes::NotRead,
    ignore_space: false,
    foreign_charset: false,
});

/// MySQL-ish text: `DELIMITER` lines (also ones that are not commands: in a statement, or not at
/// a line's start), terminators that are not `;`, executable comments, `#` and `-- ` comments,
/// backslash escapes, backticks and variables, with `;` inside them and tokens that span lines.
fn mysqlish(rng: &mut Rng, pieces: usize) -> String {
    const P: &[&str] = &[
        "SELECT 1",
        ";",
        ";",
        " ",
        "\n",
        "\n\n",
        "DELIMITER //\n",
        "delimiter $$\n",
        "DELIMITER ;\n",
        "  Delimiter\t;;\n",
        "delimiter",
        "//",
        "$$",
        ";;",
        "end$$",
        "BEGIN SELECT 1; END",
        "/*!80000 ",
        "/*! x; */",
        "*/",
        "/* c; \n */",
        "/*+ h; */",
        "# c; ' \n",
        "-- d;\n",
        "--x",
        "'a\\';\nb'",
        "\"s;\n\"",
        "`q;\n``r`",
        "@'v;'",
        "@@x.y",
        "x.y",
        "t.1e5",
        "0x1F",
        "'unterminated",
        "/* open",
        "\n;",
        ";SELECT 2",
        "\r\n",
        "\\\n",
        "\\G",
        "$t$ x;\n $t$",
        "x'4\\'; '",
    ];
    (0..pieces).map(|_| P[rng.below(P.len())]).collect()
}

/// The MySQL modes the fuzz tests read text in: the default, and dollar quotes with
/// `ANSI_QUOTES` and `NO_BACKSLASH_ESCAPES`.
const MODES: [Dialect; 2] = [
    MYSQL,
    Dialect::MySql(MySqlMode {
        ansi_quotes: true,
        no_backslash_escapes: true,
        dollar_quotes: DollarQuotes::Read,
        ignore_space: false,
        foreign_charset: false,
    }),
];

/// The lexer state at every line start of text in dialect `d`, from a lex of the whole text.
fn states_in(text: &str, d: Dialect) -> Vec<LineState> {
    let toks = lex_in(text, d);
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let pos = |off: usize| {
        let line = starts.partition_point(|s| *s <= off) - 1;
        (line, off - starts[line])
    };
    let (mut ti, mut state) = (0, LexState::default());
    starts
        .iter()
        .map(|&p| {
            while ti < toks.len() && toks[ti].end <= p {
                state = state.after(&toks[ti], text, d);
                ti += 1;
            }
            match toks.get(ti) {
                Some(t) if t.start < p && t.kind != Tok::Whitespace => {
                    let (line, byte) = pos(t.start);
                    LineState::Inside { line, byte, state }
                }
                _ => LineState::Normal(LexState { line_start: true, ..state }),
            }
        })
        .collect()
}

/// The token kind of every byte of `text`, lexed in `d` from `state`.
fn kinds_in(text: &str, d: Dialect, state: LexState) -> Vec<Tok> {
    let mut out = vec![Tok::Whitespace; text.len()];
    for t in datarig_core::sql::lexer::lex_from(text, d, state) {
        for k in &mut out[t.start..t.end] {
            *k = t.kind;
        }
    }
    out
}

fn mysql_editor(text: &str, d: Dialect) -> Editor {
    let mut e = Editor::new(text);
    e.set_language(Language::Sql(d));
    e
}

/// MySQL: the cached line states carry the terminator a `DELIMITER` line above set, whether a
/// statement has begun and an open executable comment; after edits they, and the tokens of any
/// run of lines lexed from its restart point, are the whole text's.
#[test]
fn mysql_line_states_and_screen_tokens_match_a_whole_lex_after_edits() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for round in 0..400 {
        let n = 5 + rng.below(40);
        let text = mysqlish(&mut rng, n);
        let d = MODES[round % MODES.len()];
        let mut e = mysql_editor(&text, d);
        for upto in (0..e.lines.len()).step_by(1 + rng.below(3)) {
            e.ensure_states(upto);
        }
        assert_eq!(e.states[..e.valid], states_in(&text, d)[..e.valid], "round {round}: {text:?}");
        for _ in 0..3 {
            let len = e.len_bytes();
            let mut a = rng.below(len + 1);
            let mut b = (a + rng.below(8)).min(len);
            let t = e.text();
            while !t.is_char_boundary(a) {
                a -= 1;
            }
            while !t.is_char_boundary(b) {
                b += 1;
            }
            let n = rng.below(3);
            let ins = mysqlish(&mut rng, n);
            e.replace_range(a, b, &ins);
            let t = e.text();
            let want = states_in(&t, d);
            // Up to some line first (states after the edit known only that far), then all.
            e.ensure_states(rng.below(e.lines.len()));
            assert_eq!(e.states[..e.valid], want[..e.valid], "round {round}: {t:?}");
            e.ensure_states(usize::MAX);
            assert_eq!(e.states[..e.valid], want[..], "round {round}: {t:?}");
            let first = rng.below(e.lines.len());
            let last = first + 1 + rng.below(4);
            let (base, region, state) = e.region_text(first, last);
            let (whole, part) = (kinds_in(&t, d, LexState::default()), kinds_in(&region, d, state));
            let from = e.line_start(first) - base;
            assert_eq!(
                part[from..],
                whole[base + from..base + part.len()],
                "round {round}: {t:?} lines {first}..{last}"
            );
            // Token by token too (`;;` as one terminator or two), those the region holds whole
            // (blanks aside: a run of them is cut where the region starts).
            let toks = |text: &str, st: LexState, off: usize, lo: usize, hi: usize| {
                datarig_core::sql::lexer::lex_from(text, d, st)
                    .into_iter()
                    .map(|k| (k.start + off, k.end + off, k.kind))
                    .filter(|k| k.0 >= lo && k.1 < hi && k.2 != Tok::Whitespace)
                    .collect::<Vec<_>>()
            };
            let (lo, hi) = (base + from, base + region.len());
            assert_eq!(
                toks(&region, state, base, lo, hi),
                toks(&t, LexState::default(), 0, lo, hi),
                "round {round}: {t:?} lines {first}..{last}"
            );
        }
    }
}

/// MySQL: the statement under the cursor and the completion segment, found in lines around the
/// cursor, are the whole text's (a `DELIMITER` far above the cursor included).
#[test]
fn mysql_statement_under_the_cursor_is_the_one_in_the_whole_text() {
    let mut rng = Rng(0x0DDB_A11C_0FFE_E123);
    for round in 0..200 {
        let n = 10 + rng.below(60);
        let text = mysqlish(&mut rng, n);
        let d = MODES[round % MODES.len()];
        let mut e = mysql_editor(&text, d);
        e.region = 1 + rng.below(3);
        let stmts = split_in(&text, d);
        for row in 0..e.lines.len() {
            for col in 0..=e.gcount(row) {
                e.row = row;
                e.col = col;
                let off = e.offset();
                let want =
                    statement_at(&stmts, off).map(|i| (stmts[i].start, stmts[i].end, stmts[i].body(&text).to_string()));
                assert_eq!(e.current_statement(), want, "round {round}: {text:?} at {off}");
                let (base, region, state, c) = e.completion_context();
                let (a, b) = datarig_core::sql::split::segment_at_from(&region, c, d, state);
                assert_eq!((base + a, base + b), segment_at_in(&text, off, d), "round {round}: {text:?} at {off}");
            }
        }
    }
}

/// A `DELIMITER` 5,000 lines above decides what ends the statement under the cursor, and a
/// Visual selection inside the block is split as the whole text is.
#[test]
fn mysql_delimiter_far_above_the_cursor_ends_the_statement() {
    let mut text = String::from("DELIMITER $$\n");
    for i in 0..5000 {
        text.push_str(&format!("-- filler {i}\n"));
    }
    text.push_str("CREATE PROCEDURE p() BEGIN\n  SELECT 1;\n  SELECT 2;\nEND$$\nDELIMITER ;\nSELECT 3;\n");
    let mut e = mysql_editor(&text, MYSQL);
    e.row = 5002;
    e.col = 4;
    let (_, _, body) = e.current_statement().expect("a statement");
    assert_eq!(body, "CREATE PROCEDURE p() BEGIN\n  SELECT 1;\n  SELECT 2;\nEND");
    e.row = 5006;
    let (_, _, body) = e.current_statement().expect("a statement");
    assert_eq!(body, "SELECT 3");
    // A selection of the procedure's lines is one statement.
    e.row = 5001;
    e.col = 0;
    crate::widgets::editor::tests::typ(&mut e, "Vjjj");
    let (stmts, _) = e.run_statements();
    assert_eq!(stmts, ["CREATE PROCEDURE p() BEGIN\n  SELECT 1;\n  SELECT 2;\nEND"]);
}

/// MySQL text on screen: the `DELIMITER` line as a keyword, an executable comment's opening and
/// closing in their own style with the code inside highlighted as code, `"…"` as a string,
/// backtick names as quoted names, `#` comments as comments (also on lines lexed from a state
/// below the `DELIMITER`).
#[test]
fn mysql_text_is_highlighted_as_mysql() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    let text = "DELIMITER //\nSELECT 1 /*!80000 + 1 */, \"s\", `q` # c\n//";
    let mut e = mysql_editor(text, MYSQL);
    let area = Rect::new(0, 0, 60, 4);
    let mut buf = Buffer::empty(area);
    e.render(area, &mut buf, None);
    let th = crate::theme::cur();
    let x0 = e.gutter as u16;
    let fg_at = |line: usize, col: usize| buf[(x0 + col as u16, line as u16)].fg;
    let line1 = e.lines[1].clone();
    let col = |needle: &str| line1.find(needle).expect(needle);
    assert_eq!(fg_at(0, 0), th.syn_keyword.fg.unwrap(), "DELIMITER");
    assert_eq!(fg_at(1, col("/*!")), th.syn_exec_comment.fg.unwrap());
    assert_eq!(fg_at(1, col("*/")), th.syn_exec_comment.fg.unwrap());
    assert_eq!(fg_at(1, col("+ 1")), th.syn_operator.fg.unwrap(), "code inside");
    assert_eq!(fg_at(1, col("1 */")), th.syn_number.fg.unwrap(), "code inside");
    assert_eq!(fg_at(1, col("\"s\"")), th.syn_string.fg.unwrap());
    assert_eq!(fg_at(1, col("`q`")), th.syn_quoted_ident.fg.unwrap());
    assert_eq!(fg_at(1, col("# c")), th.syn_comment.fg.unwrap());
    assert_ne!(th.syn_exec_comment.fg, th.syn_comment.fg);
}

/// A selection is split as the whole text reads it where the selection starts: after a
/// statement on its line, `DELIMITER` is no command; at a line's start below a `DELIMITER $$`,
/// `$$` ends the statements.
#[test]
fn mysql_selections_split_as_the_whole_text() {
    let mut e = mysql_editor("SELECT 1; DELIMITER //\nSELECT 2//", MYSQL);
    e.row = 0;
    e.col = 10;
    crate::widgets::editor::tests::typ(&mut e, "vG$");
    assert_eq!(e.run_statements().0, ["DELIMITER //\nSELECT 2//"]);
    let mut e = mysql_editor("DELIMITER $$\nSELECT 1; SELECT 2$$ SELECT 3$$", MYSQL);
    e.row = 1;
    e.col = 0;
    crate::widgets::editor::tests::typ(&mut e, "v$");
    assert_eq!(e.run_statements().0, ["SELECT 1; SELECT 2", "SELECT 3"]);
}

/// A byte between the characters of a terminator a `DELIMITER` far above set lies inside a
/// token (formatting a selection that ends there is refused).
#[test]
fn mysql_terminators_far_below_their_delimiter_are_one_token() {
    let mut text = String::from("DELIMITER //\n");
    for i in 0..3000 {
        text.push_str(&format!("SELECT {i}//\n"));
    }
    let mut e = mysql_editor(&text, MYSQL);
    let off = text.rfind("//").expect("//") + 1;
    assert!(e.splits_token(off));
    let mut pg = Editor::new(&text);
    assert!(!pg.splits_token(off), "PostgreSQL: two operators");
}

/// SQL Server text runs one `GO` batch at a time (a variable lives for its batch): the cursor's
/// batch is what a run takes and what is marked, the closest one before it on a `GO` line or
/// blanks; a selection runs each batch in it whole.
#[test]
fn sql_server_runs_take_whole_go_batches() {
    let text = "DECLARE @x int = 1; SELECT @x\nGO\n\nSELECT 2;\nSELECT 3 -- three\n";
    let mut e = mysql_editor(text, Dialect::Mssql);
    e.row = 0;
    e.col = 25;
    assert_eq!(e.current_statement(), Some((0, 29, "DECLARE @x int = 1; SELECT @x".into())));
    e.row = 4;
    e.col = 0;
    assert_eq!(e.current_statement().map(|s| s.2).as_deref(), Some("SELECT 2;\nSELECT 3"));
    for (row, col) in [(1, 1), (2, 0)] {
        e.row = row;
        e.col = col;
        assert_eq!(e.current_statement().map(|s| s.0), Some(0), "{row}:{col}");
    }
    e.row = 0;
    e.col = 0;
    crate::widgets::editor::tests::typ(&mut e, "VG");
    let (stmts, spans) = e.run_statements();
    assert_eq!(stmts, ["DECLARE @x int = 1; SELECT @x", "SELECT 2;\nSELECT 3"]);
    assert_eq!(spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(), [(0, 29), (34, 52)]);
}

/// SQL Server text with a `GO` line the app does not cut by (a count, more on the line, one
/// inside open text) is not cut at all: a run takes its code whole, which the app refuses.
#[test]
fn sql_server_text_with_a_go_line_not_cut_by_is_taken_whole() {
    for text in
        ["INSERT INTO t VALUES (1)\nGO 2\nSELECT 1\n", "SELECT 1\nGO;\nSELECT 2", "SELECT '\nGO\n' AS s\nGO\nSELECT 3"]
    {
        let whole = text.trim_end();
        let mut e = mysql_editor(text, Dialect::Mssql);
        e.row = 2;
        assert_eq!(e.current_statement(), Some((0, whole.len(), whole.into())), "{text:?}");
        e.row = 0;
        crate::widgets::editor::tests::typ(&mut e, "VG");
        assert_eq!(e.run_statements().0, [whole], "{text:?}");
    }
}

/// The other engines still run the statements cut at `;` (a `GO` line is text to them).
#[test]
fn other_engines_still_run_statements_cut_at_semicolons() {
    let text = "DECLARE @x int = 1; SELECT @x\nGO\n\nSELECT 2;\nSELECT 3 -- three\n";
    let maria = Dialect::MariaDb(MySqlMode::default());
    for d in [Dialect::Postgres, MYSQL, maria, Dialect::Sqlite] {
        let mut e = mysql_editor(text, d);
        e.row = 0;
        e.col = 25;
        assert_eq!(e.current_statement(), Some((20, 43, "SELECT @x\nGO\n\nSELECT 2".into())), "{d:?}");
        e.row = 4;
        e.col = 0;
        assert_eq!(e.current_statement().map(|s| s.2).as_deref(), Some("SELECT 3"), "{d:?}");
        e.row = 0;
        e.col = 0;
        crate::widgets::editor::tests::typ(&mut e, "VG");
        let (stmts, spans) = e.run_statements();
        assert_eq!(stmts, ["DECLARE @x int = 1", "SELECT @x\nGO\n\nSELECT 2", "SELECT 3"], "{d:?}");
        assert_eq!(spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(), [(0, 19), (20, 43), (44, 52)], "{d:?}");
    }
}

/// MongoDB JSON commands: lexing maps keys/operators/values cleanly, balanced `{...}` command
/// boundaries drive `current_statement` and Visual `run_statements`, and `%` ignores braces
/// inside JSON strings.
#[test]
fn mongo_json_commands_lex_split_and_match_brackets() {
    let text = "{\n  \"find\": \"customers\",\n  \"filter\": {\"note\": \"a } [ b\", \"age\": {\"$gt\": 21}, \"active\": true, \"deleted\": null}\n}\n\n{\"countDocuments\": \"customers\"}";
    let mut e = Editor::new(text);
    e.set_language(Language::Mongo);

    // Token mapping for syntax highlighting.
    let toks = e.lex(text, LexState::default());
    let kind_of = |needle: &str| {
        let start = text.find(needle).unwrap();
        toks.iter().find(|t| t.start == start && t.end == start + needle.len()).map(|t| t.kind)
    };
    assert_eq!(kind_of("\"find\""), Some(Tok::QuotedIdent));
    assert_eq!(kind_of("\"customers\""), Some(Tok::Str));
    assert_eq!(kind_of("\"$gt\""), Some(Tok::Keyword));
    assert_eq!(kind_of("21"), Some(Tok::Number));
    assert_eq!(kind_of("true"), Some(Tok::Keyword));
    assert_eq!(kind_of("null"), Some(Tok::Keyword));

    // Current statement selects the balanced `{...}` document under the cursor.
    e.row = 2;
    e.col = 10;
    let first_end = text.find("\n\n").unwrap();
    assert_eq!(e.current_statement(), Some((0, first_end, text[..first_end].to_string())));

    e.row = 5;
    e.col = 5;
    let second_start = text.rfind('{').unwrap();
    assert_eq!(e.current_statement(), Some((second_start, text.len(), text[second_start..].to_string())));

    // Visual selection splits into both balanced JSON command documents with exact byte spans.
    e.row = 0;
    e.col = 0;
    crate::widgets::editor::tests::typ(&mut e, "VG");
    let (stmts, spans) = e.run_statements();
    assert_eq!(stmts, [text[..first_end].to_string(), text[second_start..].to_string()]);
    assert_eq!(
        spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(),
        [(0, first_end), (second_start, text.len())]
    );

    // `%` on the opening `{` of the first command jumps to its matching `}` on row 3, ignoring
    // the `}` inside `"a } [ b"`.
    e.row = 0;
    e.col = 0;
    crate::widgets::editor::tests::typ(&mut e, "%");
    assert_eq!((e.row, e.col), (3, 0));
    crate::widgets::editor::tests::typ(&mut e, "%");
    assert_eq!((e.row, e.col), (0, 0));
}
