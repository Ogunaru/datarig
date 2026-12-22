//! Text the user types reaches the SQL lexer, the splitter, the classifiers, the formatter, the
//! completer, the check values, the session statements of a profile and the checks of the table
//! bar while it is being written, and a filter the bar lets through reaches the statements built
//! from it (the row count, the group count, the export, the edit and the copy of the rows it
//! shows), so none of them may panic on any text, however unfinished: a trailing backslash, a
//! string, quoted name, comment or dollar quote left open, an executable comment cut short, a
//! multi-byte character at the end. Every text here is built from an alphabet of the characters
//! those rules turn on, all of them up to a length and a fixed sample of longer ones, and fed in
//! every dialect of every engine of the engine registry ([`EngineId::ALL`], so an engine added
//! there is fed too): to the lexers and the splitter in every sql mode that changes how MySQL and
//! MariaDB text is lexed (from every lexer state), to the other entry points in every combination
//! of their sql mode flags.

use datarig_core::driver::keys::{insert_source, single_table, update_source};
use datarig_core::driver::structure::{CheckConstraint, ColumnFill, StructureColumn};
use datarig_core::driver::{Cell, ColumnMeta, ColumnOrigin, EditFormat, KeyCatalog, MySqlEdit, ValueKind};
use datarig_core::edit::{
    EditBatch, EditSql, EditTarget, Exactness, Expect, Facts, Identity, Origin, Plan, TableColumn, TableRef,
    Value as EditValue, format as edit_sql, plan, plan_problems,
};
use datarig_core::engine::EngineId;
use datarig_core::policy::Policy;
use datarig_core::profile::ConnectionConfig;
use datarig_core::profile::session::{self, Dbms, Defaults, SessionPreset, join_statements, split_statements};
use datarig_core::query::{
    CaseMode, CmpOp, ColumnFacts, ColumnKind, Cond, Filter, FilterVerdict, GroupCount, Query, TableName, Target, Value,
    and_filter, capped, check_filter, compile, compile_capped, estimate_allowed, group_count, has_subquery,
    like_contains, parse_order, recognise, render, split_terms,
};
use datarig_core::sql::complete::{Catalog, ColumnInfo, Relation, complete_in_dialect};
use datarig_core::sql::dialect::{Dialect, DollarQuotes, Language, MySqlMode};
use datarig_core::sql::format::{KeywordCase, Options, format_in};
use datarig_core::sql::lexer::{Delimiter, LexState, changes_schema_in, lex_backslash_strings, lex_from, lex_in};
use datarig_core::sql::plan::is_explain_in;
use datarig_core::sql::requote::requote_strings;
use datarig_core::sql::risk::mysql::Judge;
use datarig_core::sql::risk::{self, Classifier};
use datarig_core::sql::split::{segment_at_in, split_from, split_in};
use datarig_core::sql::values::check_values;
use std::collections::{BTreeMap, BTreeSet};

/// The characters the lexers' rules turn on, and one of two, three and four bytes: every text
/// of up to three of them is generated.
const CORE: &[&str] = &[
    "\\", "'", "\"", "`", "$", "/", "*", "!", "M", "-", "#", "@", "\n", "\r", " ", ";", "x", "0", "e", ".", "(", ")",
    "é", "あ", "🐘",
];

/// More characters the checks read (operators, brackets, a tab, NUL, a no-break space, a
/// combining mark, a byte order mark, a vertical tab and a form feed, which are blanks to some
/// engines and not to others, the letters of `\G`, `\N`, `U&`, `SELECT`, `FOR`): with [`CORE`],
/// the alphabet of every text of up to two characters and of the longer sampled ones.
const EXTRA: &[&str] = &[
    ",", ":", "=", "+", "<", ">", "&", "|", "^", "?", "[", "]", "{", "}", "_", "%", "\t", "\0", "\u{a0}", "\u{301}",
    "\u{feff}", "\x0b", "\x0c", "g", "G", "N", "u", "U", "S", "E", "L", "F", "O", "R",
];

/// [`CORE`] and [`EXTRA`].
fn alphabet() -> Vec<&'static str> {
    CORE.iter().chain(EXTRA).copied().collect()
}

/// Openings of the longer constructs, put before the generated text.
const PREFIXES: &[&str] = &[
    "",
    "/*!",
    "/*!8",
    "/*!80023",
    "/*M!",
    "/*M!100",
    "/*+",
    "$$",
    "$t$",
    "x'",
    "b'",
    "N'",
    "E'",
    "U&'",
    "_utf8mb4'",
    "@'",
    "@@",
    "--",
    "-- ",
    "#",
    "delimiter ",
    "DELIMITER //\n",
    "\\g",
    "id = 1 ",
    "id IN (",
    "SELECT ",
    ":=",
    "::",
    "||",
    "&&",
    "\\G",
    "\\N",
    "_latin1'",
    "/*+ SET_VAR(sort_buffer_size = 16M) */",
    "SELECT * FROM t WHERE (",
    "[a",
    "$a::b(",
    ":a(",
];

/// Every MySQL sql mode, each way of reading dollar quotes too (not known included).
fn mysql_modes() -> Vec<MySqlMode> {
    let mut out = Vec::new();
    for bits in 0..8u8 {
        for dollar_quotes in [DollarQuotes::NotRead, DollarQuotes::Read, DollarQuotes::NotKnown] {
            out.push(MySqlMode {
                ansi_quotes: bits & 1 != 0,
                no_backslash_escapes: bits & 2 != 0,
                dollar_quotes,
                ignore_space: bits & 4 != 0,
                foreign_charset: false,
            });
        }
    }
    out
}

/// The modes that change what the lexer reads (the others change only what a name means).
fn lexing_modes() -> Vec<MySqlMode> {
    mysql_modes().into_iter().filter(|m| !m.ignore_space).collect()
}

/// The dialect of every engine of the registry, in each of `modes` where the engine reads text
/// by a mode of the session's (MySQL and MariaDB); once where it reads it one way.
fn every_engine(modes: &[MySqlMode]) -> Vec<Dialect> {
    let mut out = Vec::new();
    for e in EngineId::ALL {
        let Some(d) = e.spec().language.sql_dialect() else { continue };
        for m in modes {
            let d = d.with_mode(*m);
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

/// Every engine, MySQL and MariaDB in every mode the lexer reads differently.
fn dialects() -> Vec<Dialect> {
    every_engine(&lexing_modes())
}

/// Every engine, MySQL and MariaDB in every combination of the sql mode flags.
fn checked_dialects() -> Vec<Dialect> {
    every_engine(&mysql_modes())
}

/// Every engine once, MySQL and MariaDB in the default sql mode.
fn one_per_engine() -> Vec<Dialect> {
    every_engine(&[MySqlMode::default()])
}

/// The texts below are fed in every SQL engine's dialect.
#[test]
fn every_engine_is_fed() {
    for e in EngineId::ALL {
        if e.spec().language.sql_dialect().is_none() {
            continue;
        }
        for (what, ds) in
            [("lexers", dialects()), ("checks", checked_dialects()), ("once-per-engine tests", one_per_engine())]
        {
            assert!(ds.iter().any(|d| d.engine() == *e), "{e:?} is fed to none of the {what}");
        }
    }
}

/// Every text of up to `n` characters of `alphabet`.
fn all_up_to(alphabet: &[&str], n: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut last = vec![String::new()];
    for _ in 0..n {
        let mut next = Vec::new();
        for s in &last {
            for c in alphabet {
                next.push(format!("{s}{c}"));
            }
        }
        out.extend(next.iter().cloned());
        last = next;
    }
    out
}

/// `n` texts of up to `max` characters of the whole alphabet after a prefix, the same on every
/// run.
fn sampled(n: usize, max: usize) -> Vec<String> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let alphabet = alphabet();
    (0..n)
        .map(|_| {
            let mut s = PREFIXES[next() as usize % PREFIXES.len()].to_string();
            for _ in 0..next() as usize % (max + 1) {
                s.push_str(alphabet[next() as usize % alphabet.len()]);
            }
            s
        })
        .collect()
}

/// The texts the lexers and the splitter are fed: every one of up to three characters of
/// [`CORE`] and of up to two of the whole alphabet; after each prefix, every one of up to two of
/// [`CORE`] and one of the whole alphabet; and a fixed sample of longer ones.
fn lexed_texts() -> Vec<String> {
    let mut out = all_up_to(CORE, 3);
    out.extend(all_up_to(&alphabet(), 2));
    for p in PREFIXES {
        for s in all_up_to(CORE, 2).into_iter().chain(all_up_to(&alphabet(), 1)) {
            out.push(format!("{p}{s}"));
        }
    }
    out.extend(sampled(2000, 32));
    out
}

/// The lexer's states a line of a longer text may start in.
fn states() -> Vec<LexState> {
    let base = LexState::default();
    let mut out = vec![base, LexState { pending: true, ..base }, LexState { exec: true, ..base }];
    out.push(LexState { line_start: false, ..base });
    for d in ["//", "$$", "\\", "é", "あい", "end"] {
        if let Some(delimiter) = Delimiter::new(d) {
            out.push(LexState { delimiter, ..base });
            out.push(LexState { delimiter, exec: true, pending: true, ..base });
        }
    }
    out
}

/// The tokens of `src` cover it, in order, each at least one character, each starting and
/// ending on a character's boundary.
fn assert_covers(src: &str, toks: &[datarig_core::sql::lexer::Token], what: &str) {
    let mut at = 0;
    for t in toks {
        assert_eq!(t.start, at, "{what}: {src:?} {toks:?}");
        assert!(t.end > t.start && t.end <= src.len(), "{what}: {src:?} {t:?}");
        assert!(src.is_char_boundary(t.end), "{what}: {src:?} {t:?}");
        let _ = t.text(src);
        at = t.end;
    }
    assert_eq!(at, src.len(), "{what}: {src:?} {toks:?}");
}

#[test]
fn the_lexers_read_every_text_into_tokens_that_cover_it() {
    let texts = lexed_texts();
    let states = states();
    for src in &texts {
        assert_covers(src, &lex_backslash_strings(src), "backslash strings");
        let _ = datarig_core::sql::lexer::mysql::has_dollar_opener(src);
        for d in dialects() {
            assert_covers(src, &lex_in(src, d), &format!("{d:?}"));
            let _ = changes_schema_in(src, d);
            let _ = is_explain_in(src, d);
        }
        for m in lexing_modes() {
            for s in &states {
                let toks = lex_from(src, Dialect::MySql(m), *s);
                assert_covers(src, &toks, &format!("{m:?} from {s:?}"));
                let mut state = *s;
                for t in &toks {
                    state = state.after(t, src, Dialect::MySql(m));
                }
            }
        }
    }
}

#[test]
fn splitting_never_panics() {
    let texts = lexed_texts();
    let states = states();
    for src in &texts {
        for d in dialects() {
            for s in split_in(src, d) {
                let _ = s.body(src);
            }
            for cursor in (0..=src.len()).filter(|&i| src.is_char_boundary(i)) {
                let _ = segment_at_in(src, cursor, d);
            }
        }
        for m in lexing_modes() {
            for s in &states {
                for stmt in split_from(src, Dialect::MySql(m), *s) {
                    let _ = stmt.body(src);
                }
            }
        }
        for dbms in Dbms::ALL {
            let parts = split_statements(dbms, src);
            let _ = join_statements(dbms, &parts);
        }
    }
}

/// The texts the slower entry points (classifiers, formatter, completer, checks) are fed.
/// Fewer than the lexers get, as each runs in every mode: every text of up to two characters of
/// the whole alphabet, every one character after each prefix, and a fixed sample of longer
/// ones after a prefix.
fn checked_texts() -> Vec<String> {
    let alphabet = alphabet();
    let mut texts = all_up_to(&alphabet, 2);
    for p in PREFIXES {
        for s in all_up_to(&alphabet, 1) {
            texts.push(format!("{p}{s}"));
        }
    }
    texts.extend(sampled(300, 32));
    texts
}

/// A profile of each engine whose session statement is `src`, under the default rules and a
/// read-only environment's: the plan of its sessions reads the statement as a start-up setting.
fn plan_sessions(src: &str) {
    for e in EngineId::ALL {
        let c = ConnectionConfig {
            driver: e.spec().key.to_string(),
            session_sql: vec![src.to_string()],
            ..ConnectionConfig::default()
        };
        for read_only in [false, true] {
            let rules = Policy { read_only, ..Policy::default() };
            let _ = session::plan(&c, &rules, Defaults::default(), &[]);
        }
    }
}

#[test]
fn the_classifiers_never_panic() {
    for src in checked_texts() {
        for d in checked_dialects() {
            let _ = Classifier::new(Language::Sql(d)).classify(&src);
        }
        // What runs a statement again or counts its rows (any result's, a console's too).
        for d in one_per_engine() {
            let c = Classifier::new(Language::Sql(d));
            let _ = c.repeatable(&src);
            let _ = c.count_query(&src);
            let _ = c.ordered(&src);
            let _ = c.reads_zone(&src);
            let _ = c.tx_step(&src);
        }
        for dbms in Dbms::ALL {
            let preset = SessionPreset::new("p", dbms, vec![src.clone()]);
            let _ = preset.problem();
            let _ = preset.read_only_refused();
        }
        plan_sessions(&src);
        for judge in mysql_modes().into_iter().flat_map(|m| [Judge::mysql(m), Judge::mariadb(m)]) {
            let _ = risk::mysql::repeatable(&src, judge);
            let _ = risk::mysql::names(&src, judge);
            let _ = risk::mysql::named(&src, judge);
            let _ = risk::mysql::reads_zone(&src, judge);
            let _ = risk::mysql::ordered(&src, judge);
            let _ = risk::mysql::count_query(&src, judge);
        }
        let _ = risk::mysql::session_set(&src);
        let mut at = 0;
        for tok in datarig_core::mongo::lex::lex(&src) {
            assert_eq!(tok.start, at, "mongo lex: {src:?} {tok:?}");
            assert!(tok.end > tok.start && tok.end <= src.len(), "mongo lex: {src:?} {tok:?}");
            assert!(src.is_char_boundary(tok.end), "mongo lex: {src:?} {tok:?}");
            at = tok.end;
        }
        assert_eq!(at, src.len(), "mongo lex coverage: {src:?}");
        for stmt in datarig_core::mongo::split::split(&src) {
            let _ = stmt.body(&src);
        }
        let mut mc = Classifier::new(Language::Mongo);
        let _ = mc.classify(&src);
        let _ = mc.repeatable(&src);
        let _ = mc.count_query(&src);
        let _ = mc.ordered(&src);
        let _ = mc.reads_zone(&src);
        let _ = mc.tx_step(&src);
    }
}

#[test]
fn formatting_requoting_and_completing_never_panic() {
    let cat = catalog();
    let path = ["shop".to_string()];
    let checks = [CheckConstraint {
        name: "c".into(),
        expression: String::new(),
        columns: vec!["name".into()],
        definition: String::new(),
    }];
    let opts = Options { case: KeywordCase::Upper, indent: 2 };
    for src in checked_texts() {
        for d in checked_dialects() {
            let _ = format_in(&src, opts, "  ", d);
            for cursor in (0..=src.len()).filter(|&i| src.is_char_boundary(i)) {
                let _ = complete_in_dialect(&src, cursor, &cat, true, &path, d);
            }
            let _ = d.unquote(&src);
            let _ = d.unquote_lenient(&src);
            let _ = d.unquote_literal(&src);
            let _ = d.literal_open("", &src);
            let _ = d.line_comment_at(&src);
            let _ = d.unparenthesized(&src);
            let _ = d.constant(&src);
            let mut check = checks.clone();
            check[0].expression = src.clone();
            check[0].definition = format!("CHECK ({src})");
            let _ = check_values(d, &check);
            let _ = and_filter(&src, "id = 1", d);
            let _ = and_filter("SELECT * FROM `shop`.`users` WHERE (id = 1)", &src, d);
        }
        for from in mysql_modes() {
            for to in lexing_modes().into_iter().filter(|m| m.dollar_quotes == DollarQuotes::NotRead) {
                let _ = requote_strings(&src, Dialect::MySql(from), Dialect::MySql(to));
            }
        }
    }
}

/// `shop.users` with a column of each kind the checks treat apart, one in mixed case.
fn catalog() -> Catalog {
    let columns = ["id:int", "name:text", "Mixed Case:text", "data:bytea", "born:timestamp", "mood:enum"]
        .iter()
        .map(|c| {
            let (n, t) = c.split_once(':').unwrap();
            ColumnInfo::new(n, t)
        })
        .collect();
    let users = Relation { schema: "shop".into(), name: "users".into(), is_view: false, columns };
    Catalog { schemas: vec!["shop".into(), "public".into()], relations: vec![users] }
}

fn target(d: Dialect) -> Target {
    let columns = vec![
        ColumnFacts::new("id", ColumnKind::Number),
        ColumnFacts::new("name", ColumnKind::Text),
        ColumnFacts::new("Mixed Case", ColumnKind::Text),
        ColumnFacts::new("data", ColumnKind::Bytes),
        ColumnFacts::new("born", ColumnKind::Other),
    ];
    Target { primary_key: vec!["id".into()], ..Target::new(d, columns) }
}

/// `shop.users` as the key catalogue knows it (`id`, `name`), and a result of those two columns.
struct Shown {
    keys: KeyCatalog,
    columns: Vec<ColumnMeta>,
    origins: Vec<Option<ColumnOrigin>>,
}

fn shown() -> Shown {
    let mut keys = KeyCatalog::default();
    keys.add_table(1, "shop", "users", [(1, "id".to_string()), (2, "name".to_string())]);
    let origins = vec![Some(ColumnOrigin::Pg { table: 1, column: 1 }), Some(ColumnOrigin::Pg { table: 1, column: 2 })];
    let columns = vec![
        ColumnMeta::new("id".into(), "int8".into(), ValueKind::Integer, origins[0].clone()),
        ColumnMeta::new("name".into(), "text".into(), ValueKind::Text, origins[1].clone()),
    ];
    Shown { keys, columns, origins }
}

/// The edit and the copy of a result read statement `sql` (in dialect `d`) for the table its
/// rows are.
fn read_back(sql: &str, d: Dialect, s: &Shown) {
    let _ = single_table(d, sql);
    let _ = datarig_core::edit::source(d, Some(&s.keys), &s.columns, sql);
    let _ = insert_source(d, Some(&s.keys), &s.origins, &["id", "name"], sql);
    let _ = update_source(d, Some(&s.keys), &s.origins, &["id", "name"], sql);
}

#[test]
fn the_table_bar_checks_never_panic() {
    let table = TableName { database: None, schema: "shop".into(), name: "users".into() };
    for src in checked_texts() {
        for d in checked_dialects() {
            let t = target(d);
            let classifier = Classifier::new(Language::Sql(d));
            for read_only in [false, true] {
                if let Ok(v) = check_filter(&src, &table, &t, &classifier, read_only) {
                    let _ = estimate_allowed(&v, &src, d);
                }
            }
            let _ = estimate_allowed(&FilterVerdict::Clear, &src, d);
            let _ = has_subquery(&src, d);
            let _ = parse_order(&src, &t);
            let _ = recognise(&src, &t);
            let _ = split_terms(&src, d);
        }
    }
}

/// A filter the bar lets through reaches the statements built from it: the count of each value
/// of a column under it (a refused one stops at the same check), the statement sent with its
/// exact count, its export with a cap, and the edit and the copy of the rows it shows. Once per
/// engine: the sql mode changes how the filter is read, which the test above feeds in every
/// mode. Any statement a console runs is read for the table of its rows too, and any text as a
/// cell's value becomes the conditions the app writes itself, in every mode the lexer reads
/// differently.
#[test]
fn what_a_filter_reaches_never_panics() {
    let table = TableName { database: None, schema: "shop".into(), name: "users".into() };
    let s = shown();
    // An integer column: every engine counts its values.
    let id = ColumnMeta::new("id".into(), "int".into(), ValueKind::Integer, None);
    // A plain filter reaches every statement built from it on every engine.
    for d in one_per_engine() {
        let (t, classifier) = (target(d), Classifier::new(Language::Sql(d)));
        let g = GroupCount {
            table: &table,
            target: &t,
            column: &id,
            enum_known: false,
            other: Some("id = 1"),
            classifier: &classifier,
            read_only: false,
        };
        assert!(group_count(&g).is_ok(), "{d:?}: {:?}", group_count(&g));
        let q =
            Query { filter: Some(Filter { text: "id = 1".into(), recognised: None }), ..Query::table(table.clone()) };
        assert!(classifier.count_query(&compile(&q, &t).sql).is_ok(), "{d:?}");
    }
    for src in checked_texts() {
        for d in one_per_engine() {
            let t = target(d);
            let classifier = Classifier::new(Language::Sql(d));
            for read_only in [false, true] {
                if check_filter(&src, &table, &t, &classifier, read_only).is_err() {
                    continue;
                }
                let g = GroupCount {
                    table: &table,
                    target: &t,
                    column: &id,
                    enum_known: false,
                    other: Some(&src),
                    classifier: &classifier,
                    read_only,
                };
                let _ = group_count(&g);
                if read_only {
                    continue;
                }
                let q = Query {
                    filter: Some(Filter { text: src.clone(), recognised: None }),
                    limit: Some(10),
                    offset: Some(3),
                    ..Query::table(table.clone())
                };
                let sent = compile(&q, &t).sql;
                let _ = classifier.count_query(&sent);
                let _ = classifier.repeatable(&sent);
                let _ = compile_capped(&q, &t);
                let _ = capped(&sent, &q, d);
                read_back(&sent, d, &s);
            }
        }
        for d in dialects() {
            read_back(&src, d, &s);
            let t = target(d);
            let value = Value::Text(src.clone());
            for cond in [
                Cond::Cmp { col: "name".into(), op: CmpOp::Eq, value: value.clone() },
                Cond::In { col: "name".into(), values: vec![value.clone(), Value::Null], negated: true },
                Cond::Like {
                    col: "name".into(),
                    pattern: like_contains(&src),
                    negated: false,
                    case: CaseMode::Insensitive,
                },
            ] {
                let _ = render(&cond, &t);
            }
        }
    }
}

/// The format a session of dialect `d`'s engine writes edits in.
fn edit_format(d: Dialect) -> EditFormat {
    match d {
        Dialect::Postgres => EditFormat::Postgres,
        Dialect::MySql(_) => EditFormat::MySql(MySqlEdit { nowait: true }),
        Dialect::MariaDb(_) => EditFormat::MariaDb,
        Dialect::Sqlite => EditFormat::Sqlite,
        Dialect::Mssql => EditFormat::Mssql,
    }
}

/// A column of the table named `name`, of `kind`, compared exactly.
fn table_column(name: &str, kind: ValueKind) -> Option<TableColumn> {
    let column = StructureColumn {
        name: name.into(),
        type_name: "text".into(),
        not_null: false,
        default: None,
        fill: ColumnFill::Default,
        enum_labels: Vec::new(),
        collation: None,
        invisible: false,
        base_type: None,
    };
    Some(TableColumn { column, kind, exact: Exactness::Exact, repeated: false })
}

/// The plan of edits in format `f` of a table whose schema, name and second column are named
/// `src`, keyed by its first column: a row's cell set to `src` (it held another value, so the
/// update is a change), a row deleted and a new row given `src`. Every statement the plan writes
/// is read back as it is made (the table's name, one statement of its kind). The plan, when it
/// was made.
fn plan_edits(src: &str, f: &dyn EditSql) -> Option<Plan> {
    let target = EditTarget {
        table: TableRef { schema: src.into(), name: src.into() },
        columns: vec![table_column("id", ValueKind::Integer), table_column(src, ValueKind::Text)],
        identity: Identity::Key { primary: true, columns: vec![0] },
        all_columns_shown: true,
        unshown_required: Vec::new(),
        withheld: None,
        choice_format: None,
    };
    let row = |r: usize| -> Vec<Cell> { vec![Some(r.to_string()), Some(format!("{src}x"))] };
    let mut b = EditBatch::new();
    b.set(&[(0, 1)], &EditValue::Text(src.into()), row);
    b.delete(&[1], row);
    b.add(1, None, vec![EditValue::Text("2".into()), EditValue::Text(src.into())]);
    let facts = Facts {
        whole: &|_, _| true,
        matches: &BTreeMap::new(),
        choices: &BTreeMap::new(),
        invalid: &BTreeSet::new(),
        invalid_for: b.revision(),
    };
    let _ = plan_problems(&target, &b, f, &facts);
    plan(&target, &b, f, &facts).ok()
}

#[test]
fn edit_plans_never_panic() {
    let formats: Vec<_> = one_per_engine().into_iter().map(|d| (d, edit_sql(edit_format(d)))).collect();
    // Plain names and a plain value make every statement, each read back: the update of the
    // first row, the delete of the second and the insert of the new row.
    for (d, f) in &formats {
        let made = plan_edits("note", f.as_ref()).unwrap_or_else(|| panic!("{d:?}: no plan"));
        let writes = |origin| made.steps.iter().any(|s| s.origin == origin && matches!(s.expect, Expect::Affected(_)));
        assert!(writes(Origin::Row(0)), "{d:?}: no update: {made:?}");
        assert!(writes(Origin::Row(1)), "{d:?}: no delete: {made:?}");
        assert!(made.steps.iter().any(|s| matches!(s.origin, Origin::New(_))), "{d:?}: no insert: {made:?}");
    }
    for src in checked_texts() {
        for (_, f) in &formats {
            plan_edits(&src, f.as_ref());
        }
    }
}
