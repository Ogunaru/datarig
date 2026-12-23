//! SQLite's row of the registry. A profile is one database file, opened in datarig's process
//! with the library compiled in: no server, no network, no other session to watch. What the app
//! does not do on SQLite yet says so ([`Why::NotBuilt`]); what the engine has no such thing for
//! says that ([`Why::NotOnEngine`]).

use super::{
    CancelRules, CatalogueRules, CountInTx, DdlOfIndex, DdlRules, DdlToConsole, EditRules, EngineFacts, EngineId,
    EngineSpec, ExportRules, Fact, FilterCalls, FilterShape, FilterSql, FilterSyntax, FormFields, GroupParts,
    InputRules, Like, NameMatch, NullSafe, ObjectTerms, OpenVerdict, PlanRules, PresetSettings, READ_ONLY_NOT_PROVEN,
    ReadOnlyProof, ResultTables, RiskRules, RoutinesShownTo, ServerFacts, SessionRules, SortRules, Support, TextRules,
    Transport, TxRules, TxStatement, TxVerdict, TypedName, ValueRules, Why,
};
use crate::driver::{
    ColumnMeta, EditFormat, ExplainFormat, Hierarchy, ReadIn, ServerMessage, SessionRole, SessionValues, StorageClass,
    ValueKind,
};
use crate::edit::input;
use crate::edit::{BitsForm, BytesForm, Invalid, TableColumn};
use crate::export::keyset::NotKeyset;
use crate::export::{self, Kind, Refused, Rule, SqlCells, SqlColumn};
use crate::profile::session::Wait;
use crate::query::{
    CaseMode, ColumnKind, Compares, GROUP_PREVIEW, LINE_BREAKS, NoEquality, Nulls, RenderError, Target,
};
use crate::sql::dialect::{Dialect, DollarQuotes, Language};
use crate::sql::risk::Classifier;
use crate::sql::risk::mysql::Judged;
use std::time::Duration;

pub static SPEC: EngineSpec = EngineSpec {
    id: EngineId::Sqlite,
    key: "sqlite",
    aliases: &["sqlite3"],
    family: &[EngineId::Sqlite],
    url_schemes: &[],
    transport: Transport::File,
    preset_key: "sqlite",
    form_key: "sqlite",
    hierarchy: Hierarchy::SchemaOnly,
    language: Language::Sql(Dialect::Sqlite),
    form: SQLITE_FORM,
    text: &SqliteText,
    risk: &SqliteRisk,
    tx: &SqliteTx,
    session: &SqliteSession,
    cancel: &SqliteCancel,
    values: &SqliteValues,
    export: Fact::Known(&SqliteExport),
    edit: Fact::Known(&SqliteEdits),
    catalogue: &SqliteCatalogue,
    ddl: Fact::Known(&SqliteDdl),
    sort: &SqliteSort,
    filter: Fact::Known(&SqliteFilter),
    plan: Fact::Known(&SqlitePlan),
    // No server: no other session to list, end or stop.
    monitor: Fact::No(Why::NotOnEngine),
};

/// The engine-only fields of the profile form: none, a file has no server's settings (its form
/// shows the file's path in place of a server's fields).
const SQLITE_FORM: FormFields =
    FormFields { statement_cache: false, server_key: false, startup_sql: true, mongo_uri: false };

/// Which plan format SQLite gives: `EXPLAIN QUERY PLAN` on every version of the library, known
/// or not (it is older than every version datarig is built with). Never measured: the plan
/// action with `ANALYZE` is refused ([`ExplainFormat::analyse_refused`]).
struct SqlitePlan;

impl PlanRules for SqlitePlan {
    fn format(&self, f: &ServerFacts) -> Fact<ExplainFormat> {
        match &f.detail {
            EngineFacts::Sqlite(_) => Fact::Known(ExplainFormat::SqliteQueryPlan),
            // Never the facts of a SQLite session.
            EngineFacts::Postgres(_)
            | EngineFacts::MySql(_)
            | EngineFacts::MariaDb(_)
            | EngineFacts::SqlServer(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    fn before_facts(&self) -> ExplainFormat {
        ExplainFormat::SqliteQueryPlan
    }
}

/// How SQLite's text is read.
struct SqliteText;

impl TextRules for SqliteText {
    /// Never: `$` starts a parameter's name in SQLite.
    fn dollar_quotes(&self, _: &ServerFacts) -> DollarQuotes {
        DollarQuotes::NotRead
    }

    /// Not located: no driver reads where the library's error is yet.
    fn error_offset(&self, _: &str, _: &ServerMessage) -> Option<(usize, Option<usize>)> {
        None
    }
}

/// How SQLite's statements are judged: by the tokens of the text ([`crate::sql::risk::sqlite`]).
struct SqliteRisk;

impl RiskRules for SqliteRisk {
    fn new_classifier(&self, lang: Language, j: Judged) -> Classifier {
        let d = lang.sql_dialect().expect("SQL engine");
        match j {
            // SQLite has no sibling engine: its text is judged on its own rules.
            Judged::Own | Judged::WithSibling => Classifier::new(Language::Sql(d)),
        }
    }

    /// No: a file has no functions of its own, and the environment's lists name a server's.
    fn read_only_calls(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// No: a file has no extensions (loading one is refused).
    fn read_only_extensions(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// Never: SQLite's results are not checked for their text style.
    fn rerun_style(&self, _: &str) -> Option<bool> {
        None
    }

    /// None either way: a filter's calls are judged by the classifier, as any statement's (a
    /// built-in reads, any other is not known: a file has no functions of its own).
    fn filter_calls(&self) -> FilterCalls {
        FilterCalls { allowed: &[], refused: &[] }
    }

    /// Never: no list of the engine's built-ins depends on the server's version.
    fn newer_builtins_unqualified(&self, _: &crate::engine::ServerFacts) -> bool {
        false
    }

    /// Never: no sibling engine runs it.
    fn refuses_m_bang(&self, _: Judged) -> bool {
        false
    }

    /// Never: SQLite has no stored functions.
    fn stored_call_hint(&self, _: Judged, _: &str) -> bool {
        false
    }
}

/// How long a session may take to answer the rollback of an idle transaction: the library
/// rolls back in the app's own process, from its journal.
const TX_ROLLBACK_ANSWER_WAIT: Duration = Duration::from_secs(10);

/// How SQLite's statements stand to the transaction open on a session.
struct SqliteTx;

impl TxRules for SqliteTx {
    /// Nothing is refused, asked about or noted: every statement may run in a transaction, none
    /// commits the open one by itself, and DDL is rolled back with it.
    fn statement(&self, _: &TxStatement) -> TxVerdict {
        TxVerdict::default()
    }

    fn rollback_wait(&self) -> Duration {
        TX_ROLLBACK_ANSWER_WAIT
    }

    /// Always: a limit is for the statement alone.
    fn count_in_tx(&self) -> CountInTx {
        CountInTx::Limited
    }

    /// Yes: in a transaction, a read holds the file's shared lock until the transaction ends,
    /// and a writer of another connection waits for it.
    fn reads_lock_rows(&self) -> bool {
        true
    }

    /// Not yet: a write's transaction held open by hand would hold the file's write lock.
    fn manual_commit(&self) -> Support {
        // Manual commit on SQLite: not offered yet (Known once it is).
        Fact::No(Why::NotBuilt)
    }
}

/// What SQLite's sessions may be given.
struct SqliteSession;

impl SessionRules for SqliteSession {
    /// A held statement keeps the file's shared lock, and the connection reads nothing beside
    /// it: a second connection to the same file reads (only a file can be opened, and no other
    /// database attached, so it sees what the tab's connection sees outside its block).
    fn peek_on_own_session(&self) -> bool {
        true
    }

    /// No setting of a connection changes how its values are shown.
    fn own_session_values(&self) -> super::OwnValues {
        super::OwnValues::Always
    }

    /// None: the library has no server to end a session.
    fn server_idle_limit(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// Only a file the connection proved read-only opens, for every role: nothing else makes
    /// a session of a file read-only.
    fn read_only_open(&self, role: SessionRole, proof: ReadOnlyProof) -> OpenVerdict {
        match (role, proof) {
            (SessionRole::Query | SessionRole::Meta | SessionRole::Monitor, ReadOnlyProof::Confirmed) => {
                OpenVerdict::Open
            }
            (SessionRole::Query | SessionRole::Meta | SessionRole::Monitor, ReadOnlyProof::Unconfirmed(detail)) => {
                OpenVerdict::Refused(detail)
            }
            (
                SessionRole::Query | SessionRole::Meta | SessionRole::Monitor,
                ReadOnlyProof::PerTransaction | ReadOnlyProof::NotAsked,
            ) => OpenVerdict::Refused(READ_ONLY_NOT_PROVEN.to_string()),
        }
    }

    fn settings(&self) -> &'static PresetSettings {
        &SQLITE_SETTINGS
    }
}

/// The settings of SQLite's presets the app reads: none (the library has no idle limit, and no
/// pragma a preset may set waits for a lock).
static SQLITE_SETTINGS: PresetSettings = PresetSettings { idle: &[], lock_waits: &[], wait: sqlite_wait };

/// The limit a value sets: never read, as no setting is.
fn sqlite_wait(_: &str) -> Wait {
    Wait::Unknown
}

/// How SQLite stops a statement.
struct SqliteCancel;

impl CancelRules for SqliteCancel {
    /// Always: the library stops a running statement of the connection when interrupted.
    fn server_cancel(&self, _: &ServerFacts) -> Support {
        Fact::Known(())
    }
}

/// How SQLite's values are typed and shown.
struct SqliteValues;

impl ValueRules for SqliteValues {
    fn input(&self) -> &'static dyn InputRules {
        &SqliteInput
    }

    /// Never: the library has no time zone of a session's.
    fn shown_in_session_zone(&self, _: ValueKind) -> bool {
        false
    }

    /// `0x`.
    fn bytes_shown_prefix(&self) -> &'static str {
        "0x"
    }

    /// `0x` and upper-case digits.
    fn bytes_shown(&self, b: &[u8]) -> String {
        format!("0x{}", b.iter().map(|b| format!("{b:02X}")).collect::<String>())
    }

    /// Bytes shown as `0x…` as a blob literal (`X'…'`, the value itself); text with a NUL with
    /// `char(0)` for each NUL joined to the rest with `||`, in parentheses (the library stops
    /// reading SQL text at a NUL; a blob cast to text would be read in the file's own text
    /// encoding, which may be UTF-16), which reads as the same text in a file of any encoding;
    /// any other value as a string, `'` doubled (a backslash is an ordinary character). `true`
    /// and `false` too, whatever the column's type is named: the library reads them bare as the
    /// integers 1 and 0, and shows no value but text so.
    fn literal(&self, kind: Kind, v: Option<&str>) -> String {
        match v {
            None => "NULL".to_string(),
            Some(v) if export::bare(kind, v) && kind != Kind::Bool => v.to_string(),
            Some(v) if kind == Kind::Bytes && export::mysql_hex(v) => format!("X'{}'", &v[2..]),
            Some(v) if v.contains('\0') => {
                let mut parts = Vec::new();
                for (i, part) in v.split('\0').enumerate() {
                    if i > 0 {
                        parts.push("char(0)".to_string());
                    }
                    if !part.is_empty() {
                        parts.push(Dialect::Sqlite.quote_literal(part));
                    }
                }
                format!("({})", parts.join(" || "))
            }
            Some(v) => Dialect::Sqlite.quote_literal(v),
        }
    }

    /// Each value only as what it holds. A column that is not `STRICT` holds values of any kind
    /// and a cell carries its text only, so a form two kinds of value are shown in is refused
    /// ([`export::NotWhole::ShownAlike`]): `0x…` (bytes, text that is not UTF-8, text that spells
    /// them) and `Inf` (a float's infinity, the text) in every column, and a number too in a
    /// column whose values are stored as they come ([`stored_as_they_come`]), where the integer
    /// `1` and the text `'1'` are both shown `1` and nothing converts the literal back. Any other
    /// value is text, which no value of another kind is shown as.
    fn sql_cells(&self, columns: &[SqlColumn], _: &ReadIn, _: Option<&str>) -> Result<SqlCells, Refused> {
        let names = columns.iter().map(|c| c.name.to_string()).collect();
        let rules = columns
            .iter()
            .map(|c| if stored_as_they_come(c.kind, c.type_name) { Rule::AsTheyCome } else { Rule::OwnKind })
            .collect();
        Ok(SqlCells { names, rules })
    }

    /// None: the library takes a value for any column.
    fn insert_overriding(&self, _: bool) -> &'static str {
        ""
    }

    /// No: the library has no type of a time with a time zone.
    fn zoned_literal(&self, _: &ServerFacts) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// A blob as `X'…'`, a real's infinity as `9e999` or `-9e999` (the library reads a number
    /// past the largest double as one), another integer or real bare (the shortest text that
    /// reads back as the same double), text as [`SqliteValues::literal`] writes text. None for
    /// text that is not UTF-8 (a literal of SQL text is UTF-8 here, and a blob cast to text is
    /// read in the file's own encoding), nor for a form a class is never shown in.
    fn class_literal(&self, class: StorageClass, v: &str) -> Option<String> {
        match class {
            StorageClass::Blob if export::mysql_hex(v) => Some(format!("X'{}'", &v[2..])),
            StorageClass::Real if v == "Inf" => Some("9e999".to_string()),
            StorageClass::Real if v == "-Inf" => Some("-9e999".to_string()),
            StorageClass::Integer | StorageClass::Real if export::sql_number(v) => Some(v.to_string()),
            StorageClass::Text => Some(self.literal(Kind::Text, Some(v))),
            _ => None,
        }
    }

    /// As [`SqliteValues::literal`] writes `v`: a number written bare holds its form's class (an
    /// integer, or a real with a point or an exponent), bytes written `X'…'` a blob, anything
    /// else text.
    fn literal_class(&self, kind: Kind, v: &str) -> Option<StorageClass> {
        Some(match kind {
            _ if export::bare(kind, v) && kind != Kind::Bool => StorageClass::of_shown(v),
            Kind::Bytes if export::mysql_hex(v) => StorageClass::Blob,
            _ => StorageClass::Text,
        })
    }
}

/// Whether a result column of `kind`, declared `type_name`, stores its values as they come,
/// converting none: a `BLOB` column, one without a declared type (an expression too) and an `ANY`
/// one (a `STRICT` table's; on another table `ANY` has the numeric affinity, taken the same here,
/// as by the filters and the edits).
fn stored_as_they_come(kind: ValueKind, type_name: &str) -> bool {
    let t = type_name.trim();
    kind == ValueKind::Bytes || (kind == ValueKind::Other && t.is_empty()) || t.eq_ignore_ascii_case("ANY")
}

/// Whether a value typed into a cell is a value of its column on SQLite: as the library stores
/// it (a 64-bit integer, a double, text, a blob). The kinds the library has no storage class
/// for are refused.
struct SqliteInput;

impl InputRules for SqliteInput {
    /// A 64-bit integer.
    fn integer(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let digits = input::whole_digits(s)?;
        input::whole_in(s, digits, Some((i64::MIN.into(), i64::MAX.into())), &c.column.type_name)
    }

    /// A number as SQLite writes one.
    fn decimal(&self, _: &TableColumn, s: &str) -> Result<(), Invalid> {
        input::float_form(s)
    }

    /// A double that holds the number as typed.
    fn float(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let type_name = &c.column.type_name;
        input::float_form(s)?;
        let (_, stored) = input::float_read(s, false, type_name)?;
        if input::digits_of(s).is_none() || input::digits_of(s) != input::digits_of(&stored) {
            return Err(Invalid::Rounded { type_name: type_name.to_string(), stored: input::plain_float(&stored) });
        }
        Ok(())
    }

    /// Never a kind of SQLite's values.
    fn date(&self, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotDate)
    }

    /// Never a kind of SQLite's values.
    fn timestamp(&self, _: &TableColumn, _: bool, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotTimestamp)
    }

    /// `0x` and upper-case hexadecimal digits in pairs.
    fn bytes(&self, _: &TableColumn, s: &str) -> Result<(), Invalid> {
        let hex = s.strip_prefix("0x").filter(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F')));
        hex.is_some_and(|h| h.len() % 2 == 0).then_some(()).ok_or(Invalid::NotBytes { form: BytesForm::ZeroX })
    }

    /// Never a kind of SQLite's values.
    fn bits(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotBits { form: BitsForm::Digits })
    }

    /// Any text: the library keeps no length of a column's type.
    fn text(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Ok(())
    }

    /// Anything: the library stores any value in a column that is not `STRICT`.
    fn other(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Ok(())
    }

    /// Never a kind of SQLite's values.
    /// Only the same text: a column of any type stores a value by what it looks like.
    fn same_value(&self, _: &TableColumn, _: &str, _: &str) -> bool {
        false
    }

    fn interval(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotTime)
    }
}

/// How SQLite's catalogue names what a result reads.
struct SqliteCatalogue;

impl CatalogueRules for SqliteCatalogue {
    /// By name: the library says the name of a result column's table.
    fn result_tables(&self) -> ResultTables {
        ResultTables::ByName
    }

    /// As written: a declared type is the text of the table's definition.
    fn short_type(&self, ty: &str) -> String {
        ty.to_string()
    }

    /// Not built: a virtual table's hidden columns, which `SELECT *` leaves out, are marked but
    /// never named by a read.
    fn invisible(&self) -> Fact<()> {
        Fact::No(Why::NotBuilt)
    }

    /// Yes: the key read takes every foreign key from `pragma_foreign_key_list`, its target by
    /// name (a table the file does not have too), and whether the connection checks it
    /// (`foreign_keys`, a setting of each connection).
    fn links(&self) -> Fact<()> {
        Fact::Known(())
    }

    /// Each column of any statement, by the names the library gives.
    fn origins_of_one_table_only(&self) -> bool {
        false
    }

    /// Relational tables.
    fn object_terms(&self) -> ObjectTerms {
        ObjectTerms::Tables
    }
}

/// How SQLite's DDL is shown: the file's own `CREATE` text.
struct SqliteDdl;

impl DdlRules for SqliteDdl {
    /// Its own: a `CREATE INDEX` is its own text (one SQLite made for a constraint has none: the
    /// driver answers with its table's).
    fn index_ddl(&self) -> DdlOfIndex {
        DdlOfIndex::Own
    }

    /// As read: SQLite has no modes that change how the text reads.
    fn to_console(&self) -> DdlToConsole {
        DdlToConsole::AsRead
    }

    /// Backticks, one of the quotes SQLite reads: an attached database is the only level above
    /// a table.
    fn typed_name(&self) -> TypedName {
        TypedName::Backticks
    }

    /// Never hidden: SQLite has no stored routines.
    fn routines_shown_to(&self) -> RoutinesShownTo {
        RoutinesShownTo::NeverHidden
    }
}

/// How SQLite orders and pages a table's rows.
struct SqliteSort;

impl SortRules for SqliteSort {
    /// Yes: NULL sorts as smaller than any value.
    fn nulls_low(&self) -> bool {
        true
    }

    fn nulls_key(&self, col: &str, dir: &str, n: Nulls) -> String {
        match n {
            Nulls::First => format!("{col} {dir} NULLS FIRST"),
            Nulls::Last => format!("{col} {dir} NULLS LAST"),
        }
    }

    fn typed_nulls(&self) -> bool {
        true
    }

    /// Any column whose name differs from it only in ASCII case.
    fn names(&self) -> NameMatch {
        NameMatch::AnyCase
    }

    /// `LIMIT`, and `OFFSET` after it. There is no `OFFSET` without a `LIMIT`: a negative one
    /// stands for none.
    fn cap(&self, sql: &str, limit: Option<u64>, offset: Option<u64>) -> String {
        match (limit, offset) {
            (Some(n), Some(m)) => format!("{sql} LIMIT {n} OFFSET {m}"),
            (Some(n), None) => format!("{sql} LIMIT {n}"),
            (None, Some(m)) => format!("{sql} LIMIT -1 OFFSET {m}"),
            (None, None) => sql.to_string(),
        }
    }

    /// Always quoted: a bare name may be a keyword the library reads as one.
    fn name(&self, lang: Language, name: &str) -> String {
        lang.sql_dialect().expect("SQL engine").force_quote_ident(name)
    }

    /// The names of [`BARE_CALLS`].
    fn bare_call(&self, name: &str) -> bool {
        BARE_CALLS.iter().any(|c| c.eq_ignore_ascii_case(name))
    }
}

/// The words the library reads, written bare, as the value of the time of the statement rather
/// than as a column of that name.
const BARE_CALLS: [&str; 3] = ["CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP"];

/// Which edits of a result's rows SQLite takes.
struct SqliteEdits;

impl EditRules for SqliteEdits {
    /// SQLite's, on every version of the library: the statements need nothing a version lacks.
    fn writer(&self, f: &ServerFacts) -> Fact<EditFormat> {
        match &f.detail {
            EngineFacts::Sqlite(_) => Fact::Known(EditFormat::Sqlite),
            // Never the facts of a SQLite session.
            EngineFacts::Postgres(_)
            | EngineFacts::MySql(_)
            | EngineFacts::MariaDb(_)
            | EngineFacts::SqlServer(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    /// Always: the structure is read from the file's own definition, which hides no column.
    fn duplicates_choice(&self, _: Option<&ServerFacts>, _: Option<&ServerFacts>, _: EditFormat) -> Support {
        Fact::Known(())
    }

    /// None: no Apply refusal of SQLite's says to run a statement.
    fn keeps_pending(&self, _: Language, _: &str) -> bool {
        false
    }
}

/// How SQLite's tables are read for an export.
struct SqliteExport;

impl ExportRules for SqliteExport {
    /// An integer or text column (by its declared type's affinity). A float rounds; a column of
    /// the numeric affinity or of none holds values of any kind, which sort by kind before
    /// value; and a bytes column may hold text, which is shown as bytes are when it spells them
    /// (`'0x01'`), and sorts before every blob.
    fn key_kind(&self, c: &ColumnMeta, _: bool) -> Result<Kind, NotKeyset> {
        match c.kind {
            ValueKind::Integer => Ok(Kind::Number),
            ValueKind::Text => Ok(Kind::Text),
            _ => Err(NotKeyset::Kind(c.name.clone())),
        }
    }

    /// A row value (`("a", "b") > (1, 'x')`), which the library reads from the key's index on;
    /// `None` when a value is not of its column's kind as written, so that it might compare as
    /// another kind (a column that is not `STRICT` holds any): a number not written bare, text
    /// written otherwise than as a plain string or shown as bytes are (`0x…`: a blob, or text
    /// that is not UTF-8), and any bytes.
    fn after(&self, names: &[String], values: &[String], kinds: &[Kind]) -> Option<String> {
        let exact = |(v, k): (&String, &Kind)| match k {
            Kind::Number => export::sql_number(v),
            Kind::Text => {
                Dialect::Sqlite.unquote_literal(v).is_some_and(|t| !export::mysql_hex(&t)) && v.starts_with('\'')
            }
            _ => false,
        };
        if names.is_empty() || names.len() != values.len() || !values.iter().zip(kinds).all(exact) {
            return None;
        }
        Some(match (names, values) {
            ([n], [v]) => format!("{n} > {v}"),
            _ => format!("({}) > ({})", names.join(", "), values.join(", ")),
        })
    }

    /// Always: the library gives text as it is stored (text that is not UTF-8 comes as bytes).
    fn text_read_whole(&self, _: Option<&SessionValues>) -> bool {
        true
    }

    /// Never: the library reads in the app's own process.
    fn drops_slow_readers(&self) -> bool {
        false
    }
}

/// How SQLite's filter text is written.
struct SqliteFilter;

static SQLITE_FILTER_SYNTAX: FilterSyntax = FilterSyntax {
    numbers_as_doubles: false,
    zoned_instants: false,
    null_safe: NullSafe::DistinctFrom,
    ilike: false,
    hex_strings: true,
    pg_strings: false,
    // `|` and `&` bind tighter than a comparison: a level holding one is kept whole.
    loose_ops: true,
    not_caution: false,
    interval_and: false,
    plans_subqueries: false,
    m_bang: false,
    shape: FilterShape::Tokens,
    ci_collations: false,
    bracket_sets: false,
    // `?`, `?1`, `:a`, `@a`, `$a`, `#a`: the filter binds no value. One left open (`$a(`) would
    // take the parenthesis the app writes after the filter.
    unbound_params: true,
    unknown_calls_asked: false,
    bool_words: true,
    iso_dates: false,
};

impl FilterSql for SqliteFilter {
    fn syntax(&self) -> &'static FilterSyntax {
        &SQLITE_FILTER_SYNTAX
    }

    /// The library's own: a character it does not know (a backslash), a blob that is not whole
    /// bytes of hex digits, a number followed by name characters, a NUL.
    fn unreadable(&self, text: &str) -> Option<usize> {
        crate::sql::lexer::sqlite::unreadable(text)
    }

    /// `'…'`, `'` doubled (a backslash is an ordinary character); a line break or a NUL as
    /// `char(n)` joined to the rest with `||`, in parentheses, which reads as the same text in a
    /// file of any text encoding.
    fn text_literal(&self, t: &Target, s: &str) -> String {
        if !s.contains(LINE_BREAKS) && !s.contains('\0') {
            return t.dialect.quote_literal(s);
        }
        let mut parts = Vec::new();
        let mut rest = s;
        while let Some(at) = rest.find(['\n', '\r', '\0']) {
            if at > 0 {
                parts.push(t.dialect.quote_literal(&rest[..at]));
            }
            parts.push(format!("char({})", u32::from(rest.as_bytes()[at])));
            rest = &rest[at + 1..];
        }
        if !rest.is_empty() {
            parts.push(t.dialect.quote_literal(rest));
        }
        format!("({})", parts.join(" || "))
    }

    /// `X'…'`.
    fn bytes_literal(&self, _: &Target, b: &[u8]) -> String {
        format!("X'{}'", crate::query::hex(b, true))
    }

    fn null_safe(&self, col: &str, lit: &str, negated: bool) -> String {
        match negated {
            false => format!("{col} IS NOT DISTINCT FROM {lit}"),
            true => format!("{col} IS DISTINCT FROM {lit}"),
        }
    }

    /// `LIKE`, which the library reads without the case of ASCII letters (unless the session set
    /// `case_sensitive_like`) and whatever the column's collation; without case, `lower(…) LIKE
    /// lower(…)`, which holds under that setting too. The library folds the case of ASCII
    /// letters only: a pattern without case that holds another letter with a case is refused.
    fn like(&self, t: &Target, c: &Like<'_>) -> Result<String, RenderError> {
        let d = t.dialect;
        let p = self.text_literal(t, c.pattern);
        let e = d.quote_literal(&c.escape.to_string());
        let col = SqliteSort.name(Language::Sql(d), c.col);
        let not = if c.negated { "NOT " } else { "" };
        match c.case {
            CaseMode::Server => Ok(format!("{col} {not}LIKE {p} ESCAPE {e}")),
            CaseMode::Insensitive
                if c.pattern.chars().any(|ch| !ch.is_ascii() && (ch.is_lowercase() || ch.is_uppercase())) =>
            {
                Err(RenderError::CaseNotAscii(c.col.to_string()))
            }
            CaseMode::Insensitive => Ok(format!("lower({col}) {not}LIKE lower({p}) ESCAPE {e}")),
        }
    }

    /// Integers, floats, text and bytes, and a column of the numeric affinity (`NUMERIC`,
    /// `DECIMAL`, `DATE`, …), whose literal the library converts as it stores a value; a column
    /// declared without a type converts nothing (nor does a `STRICT` table's `ANY` one), so a
    /// value shown as `5` may be the integer or the text: none of its values is compared.
    fn compares(&self, m: &ColumnMeta, _: bool) -> Result<Compares, NoEquality> {
        // `ANY`: a `STRICT` table stores its values as they come, as a column without a type.
        if m.type_name.trim().eq_ignore_ascii_case("ANY") {
            return Err(NoEquality);
        }
        match m.kind {
            ValueKind::Integer | ValueKind::Float | ValueKind::Text | ValueKind::Bytes => Ok(Compares::Order),
            ValueKind::Other if !m.type_name.trim().is_empty() => Ok(Compares::Order),
            _ => Err(NoEquality),
        }
    }

    /// Every value measured as bytes (a column that is not `STRICT` holds text of any length
    /// whatever its type), sent only when it is at most [`GROUP_PREVIEW`] bytes long.
    fn group_parts(&self, _: &ColumnMeta, quoted: &str) -> GroupParts {
        let c = quoted;
        let len = format!("length(CAST({c} AS BLOB))");
        GroupParts {
            preview: format!("CASE WHEN {len} <= {GROUP_PREVIEW} THEN {c} END"),
            length: len,
            count: "count(*)",
        }
    }

    /// Always: the library reads every character of a string as written.
    fn plain_text(&self, _: Option<&SessionValues>) -> bool {
        true
    }

    fn keywords(&self) -> &'static [&'static str] {
        SQLITE_CONDITION_KEYWORDS
    }

    /// None: a hidden column (a virtual table's) is matched with the module's own operators.
    fn catalogue_meta(&self, _: &str, _: &str) -> Option<ColumnMeta> {
        None
    }

    /// Never: the library has no time zone of a session's.
    fn catalogue_zoned(&self, _: &str) -> bool {
        false
    }

    /// By the declared type's affinity, as a result's column kind is: integer and float
    /// [`ColumnKind::Number`], text, bytes; the numeric affinity and none
    /// [`ColumnKind::Other`].
    fn catalogue_kind(&self, type_name: &str) -> ColumnKind {
        let t = type_name.to_ascii_uppercase();
        if t.contains("INT") {
            ColumnKind::Number
        } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
            ColumnKind::Text
        } else if t.contains("BLOB") {
            ColumnKind::Bytes
        } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
            ColumnKind::Number
        } else {
            ColumnKind::Other
        }
    }
}

/// The keywords a condition is written with on SQLite, sorted ([`FilterSql::keywords`]).
const SQLITE_CONDITION_KEYWORDS: &[&str] = &[
    "AND",
    "BETWEEN",
    "CASE",
    "CAST",
    "COLLATE",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DISTINCT",
    "ELSE",
    "END",
    "ESCAPE",
    "EXISTS",
    "FALSE",
    "FROM",
    "GLOB",
    "IN",
    "IS",
    "ISNULL",
    "LIKE",
    "NOT",
    "NOTNULL",
    "NULL",
    "OR",
    "THEN",
    "TRUE",
    "WHEN",
];
