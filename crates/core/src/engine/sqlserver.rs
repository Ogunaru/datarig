//! SQL Server's row of the registry. A profile reaches one database of a server (or of Azure SQL
//! Database or Managed Instance) over TDS. What the app does not do on SQL Server yet says so
//! ([`Why::NotBuilt`]); what the engine has no such thing for says that ([`Why::NotOnEngine`]).
//!
//! Read-only profiles open on SQL Server only when the login's permissions prove it can write
//! nothing: no setting of a session makes it read-only (`ApplicationIntent=ReadOnly` only routes
//! a login to a readable secondary; a primary or a lone server still writes), and a database's
//! own read-only state covers that one database, not the others a statement may name. The
//! driver reads the proof from the server when each session opens; the statement classifier
//! stays the second guard.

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
use crate::edit::input::{self, TypeName};
use crate::edit::{BitsForm, BytesForm, Invalid, TableColumn};
use crate::export::keyset::{self, NotKeyset};
use crate::export::{self, Kind, NotWhole, Refused, Rule, SqlCells, SqlColumn};
use crate::profile::dsn::Scheme;
use crate::profile::session::Wait;
use crate::query::{
    CaseMode, ColumnKind, Compares, GROUP_PREVIEW, LINE_BREAKS, NoEquality, Nulls, RenderError, Target, base_type,
};
use crate::sql::dialect::{Dialect, DollarQuotes, Language};
use crate::sql::ident;
use crate::sql::risk::mysql::Judged;
use crate::sql::risk::{Classifier, mssql};
use std::time::Duration;

mod code_page;

use code_page::CodePage;

pub static SPEC: EngineSpec = EngineSpec {
    id: EngineId::SqlServer,
    key: "sqlserver",
    aliases: &["mssql"],
    family: &[EngineId::SqlServer],
    url_schemes: &["sqlserver", "mssql"],
    transport: Transport::Network { scheme: Scheme::SqlServer, ssh: true },
    preset_key: "sqlserver",
    form_key: "sqlserver",
    hierarchy: Hierarchy::DatabaseSchema,
    language: Language::Sql(Dialect::Mssql),
    form: MSSQL_FORM,
    text: &MssqlText,
    risk: &MssqlRisk,
    tx: &MssqlTx,
    session: &MssqlSession,
    cancel: &MssqlCancel,
    values: &MssqlValues,
    export: Fact::Known(&MssqlExport),
    edit: Fact::Known(&MssqlEdits),
    catalogue: &MssqlCatalogue,
    ddl: Fact::Known(&MssqlDdl),
    sort: &MssqlSort,
    filter: Fact::Known(&MssqlFilter),
    plan: Fact::Known(&MssqlPlan),
    monitor: Fact::No(Why::NotBuilt),
};

/// The engine-only fields of the profile form: none (TDS has no statement cache of the client's
/// and no server key to pin).
const MSSQL_FORM: FormFields =
    FormFields { statement_cache: false, server_key: false, startup_sql: true, mongo_uri: false };

/// Which plan format SQL Server gives: the XML showplan on every version the driver works with
/// (2017 on), known or not, and on Azure SQL Database and Managed Instance. Measured with
/// `STATISTICS XML` ([`ExplainFormat::MssqlShowplanXml`]).
struct MssqlPlan;

impl PlanRules for MssqlPlan {
    fn format(&self, f: &ServerFacts) -> Fact<ExplainFormat> {
        match &f.detail {
            EngineFacts::SqlServer(_) => Fact::Known(ExplainFormat::MssqlShowplanXml),
            // Never the facts of a SQL Server session.
            EngineFacts::Postgres(_)
            | EngineFacts::MySql(_)
            | EngineFacts::MariaDb(_)
            | EngineFacts::Sqlite(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    fn before_facts(&self) -> ExplainFormat {
        ExplainFormat::MssqlShowplanXml
    }
}

/// Which edits of a result's rows SQL Server takes.
struct MssqlEdits;

impl EditRules for MssqlEdits {
    /// SQL Server's, on every version the driver serves: the statements need nothing a version
    /// lacks.
    fn writer(&self, f: &ServerFacts) -> Fact<EditFormat> {
        match &f.detail {
            EngineFacts::SqlServer(_) => Fact::Known(EditFormat::Mssql),
            // Never the facts of a SQL Server session.
            EngineFacts::Postgres(_)
            | EngineFacts::MySql(_)
            | EngineFacts::MariaDb(_)
            | EngineFacts::Sqlite(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    /// Not built: a row found by its values that matches several rows is refused, whatever
    /// they hold.
    fn duplicates_choice(&self, _: Option<&ServerFacts>, _: Option<&ServerFacts>, _: EditFormat) -> Support {
        Fact::No(Why::NotBuilt)
    }

    /// `SET ANSI_WARNINGS ON`, alone.
    fn keeps_pending(&self, lang: Language, sql: &str) -> bool {
        let Some(d) = lang.sql_dialect() else { return false };
        crate::sql::lexer::is_statement(sql, d, &["SET", "ANSI_WARNINGS", "ON"])
    }
}

/// How SQL Server's text is read.
struct MssqlText;

impl TextRules for MssqlText {
    /// Never: `$` starts money (`$1.00`) or a pseudo-column (`$action`) in T-SQL.
    fn dollar_quotes(&self, _: &ServerFacts) -> DollarQuotes {
        DollarQuotes::NotRead
    }

    /// Not located: no driver reads where the server's error is yet (its line number counts
    /// from the batch's start).
    fn error_offset(&self, _: &str, _: &ServerMessage) -> Option<(usize, Option<usize>)> {
        None
    }
}

/// How SQL Server's statements are judged: by the tokens of the text
/// ([`crate::sql::risk::mssql`]).
struct MssqlRisk;

impl RiskRules for MssqlRisk {
    fn new_classifier(&self, lang: Language, j: Judged) -> Classifier {
        let d = lang.sql_dialect().expect("SQL engine");
        match j {
            // SQL Server has no sibling engine: its text is judged on its own rules.
            Judged::Own | Judged::WithSibling => Classifier::new(Language::Sql(d)),
        }
    }

    /// Not built: read-only profiles do not open on SQL Server.
    fn read_only_calls(&self) -> Support {
        Fact::No(Why::NotBuilt)
    }

    /// No: SQL Server has no extensions.
    fn read_only_extensions(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// Never: SQL Server's results are not checked for their text style.
    fn rerun_style(&self, _: &str) -> Option<bool> {
        None
    }

    /// None either way: a filter's calls are judged by the classifier, as any statement's (a
    /// built-in on its list reads, any other is not known).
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

    /// Never: read-only profiles do not open on SQL Server, so no call is refused for one.
    fn stored_call_hint(&self, _: Judged, _: &str) -> bool {
        false
    }
}

/// How long a session may take to answer the rollback of an idle transaction: the server
/// undoes the transaction's log records before it answers, as long as they took.
const TX_ROLLBACK_ANSWER_WAIT: Duration = Duration::from_secs(60);

/// How SQL Server's statements stand to the transaction open on a session.
struct MssqlTx;

impl TxRules for MssqlTx {
    /// Nothing is refused, asked about or noted: what cannot run in a transaction (`CREATE
    /// DATABASE`, `BACKUP`, `RESTORE`, …) the server refuses itself, and nothing commits by
    /// itself.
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

    /// Yes: under `READ COMMITTED` without row versioning a read waits for the rows it reads,
    /// and under `REPEATABLE READ` or `SERIALIZABLE` it holds its locks to the transaction's
    /// end.
    fn reads_lock_rows(&self) -> bool {
        true
    }

    /// Yes: the session opens a transaction right before the first statement that may write,
    /// as a request of its own, and ends every level of it when asked.
    fn manual_commit(&self) -> Support {
        Fact::Known(())
    }
}

/// What SQL Server's sessions may be given.
struct MssqlSession;

impl SessionRules for MssqlSession {
    /// A held response keeps its request open, and the session reads nothing beside it.
    fn peek_on_own_session(&self) -> bool {
        true
    }

    /// Values come as the server stores them (its language and date format change only how a
    /// literal is read, and the app writes those so that every setting reads them alike); only
    /// `TEXTSIZE` changes what is shown, by cutting long values. And with
    /// `IMPLICIT_TRANSACTIONS` on a read opens a transaction the session says only once its
    /// result ended.
    fn own_session_values(&self) -> super::OwnValues {
        super::OwnValues::AsOpened
    }

    /// None: the server ends no idle session by a setting of the session's.
    fn server_idle_limit(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// A query or metadata session whose login the server's facts proved can write nothing
    /// ([`ReadOnlyProof::Confirmed`]); refused with what the facts said otherwise, and when
    /// nothing was proved. A monitor session is not built.
    fn read_only_open(&self, role: SessionRole, proof: ReadOnlyProof) -> OpenVerdict {
        match (role, proof) {
            (SessionRole::Query | SessionRole::Meta, ReadOnlyProof::Confirmed) => OpenVerdict::Open,
            (SessionRole::Query | SessionRole::Meta, ReadOnlyProof::Unconfirmed(why)) => OpenVerdict::Refused(why),
            (SessionRole::Query | SessionRole::Meta, ReadOnlyProof::PerTransaction | ReadOnlyProof::NotAsked)
            | (SessionRole::Monitor, _) => OpenVerdict::Refused(READ_ONLY_NOT_PROVEN.to_string()),
        }
    }

    fn settings(&self) -> &'static PresetSettings {
        &MSSQL_SETTINGS
    }
}

/// The settings of SQL Server's presets the app reads: `SET LOCK_TIMEOUT`, one limit for every
/// lock wait; the server has no idle limit of a session's.
static MSSQL_SETTINGS: PresetSettings =
    PresetSettings { idle: &[], lock_waits: &[("lock_timeout", 0..2)], wait: mssql_wait };

/// The limit `value` (as written) of `SET LOCK_TIMEOUT` sets: a whole number of milliseconds,
/// from 0 (a lock held elsewhere fails the statement at once) up to the largest the server
/// takes; `-1` waits for ever. Any other form is `Unknown` on purpose.
fn mssql_wait(value: &str) -> Wait {
    let digits = |t: &str| !t.is_empty() && t.len() <= 10 && t.bytes().all(|b| b.is_ascii_digit());
    match value.parse::<i64>() {
        Ok(-1) if value == "-1" => Wait::NoLimit,
        Ok(n) if digits(value) && (0..=i64::from(i32::MAX)).contains(&n) => {
            Wait::Limit(Duration::from_millis(n.unsigned_abs()))
        }
        _ => Wait::Unknown,
    }
}

/// How SQL Server stops a statement.
struct MssqlCancel;

impl CancelRules for MssqlCancel {
    /// Always: TDS's attention signal, sent on the session's own connection, stops its batch on
    /// every version.
    fn server_cancel(&self, _: &ServerFacts) -> Support {
        Fact::Known(())
    }
}

/// How SQL Server's values are typed and shown.
struct MssqlValues;

impl ValueRules for MssqlValues {
    fn input(&self) -> &'static dyn InputRules {
        &MssqlInput
    }

    /// Never: the server has no time zone of a session's (`datetimeoffset` carries its own).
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

    /// A boolean (`bit`) as `1` or `0` (T-SQL has no `TRUE`); bytes shown as `0x…` as they are,
    /// a binary literal; a date alone as a typed literal, `CAST(N'2026-01-02' AS date)`, which
    /// the server reads alike under every `DATEFORMAT` and language, so that a column of another
    /// type converts it from the date (as text, `N'2026-01-02'`, a `datetime` or `smalldatetime`
    /// reads it by the session's `DATEFORMAT`: 1 February under `SET LANGUAGE British`, and the
    /// 13th is no date); any other value as a Unicode string (`N'…'`, `'` doubled; a backslash is
    /// an ordinary character), so that no character is lost to a code page.
    fn literal(&self, kind: Kind, v: Option<&str>) -> String {
        match v {
            None => "NULL".to_string(),
            Some("true") if kind == Kind::Bool => "1".to_string(),
            Some("false") if kind == Kind::Bool => "0".to_string(),
            Some(v) if export::bare(kind, v) => v.to_string(),
            Some(v) if kind == Kind::Bytes && export::mysql_hex(v) => v.to_string(),
            Some(v) if kind == Kind::Date => format!("CAST({} AS date)", ident::mssql::quote_literal(v)),
            Some(v) => ident::mssql::quote_literal(v),
        }
    }

    /// Bytes in the form they are shown in. A date and time (`datetime`, `smalldatetime`,
    /// `datetime2`, `datetimeoffset`) with a `T` between them ([`export::iso_date_time`]), as the
    /// edits write it: the server reads `2026-01-02 10:00:00` for a `datetime` by the session's
    /// `DATEFORMAT`, and the form with a `T` alike under every setting. A `sql_variant` is refused
    /// for any value ([`NotWhole::Variant`]): it is shown as the value it holds, and written it
    /// would be text, stored as `nvarchar`. Any other value as [`MssqlValues::literal`] writes it.
    fn sql_cells(&self, columns: &[SqlColumn], _: &ReadIn, _: Option<&str>) -> Result<SqlCells, Refused> {
        let names = columns.iter().map(|c| c.name.to_string()).collect();
        let rules = columns
            .iter()
            .map(|c| match c.kind {
                _ if c.type_name.eq_ignore_ascii_case("sql_variant") => Rule::Refuse(NotWhole::Variant),
                ValueKind::Bytes => Rule::Shown,
                ValueKind::Timestamp | ValueKind::TimestampTz => Rule::IsoDateTime,
                _ => Rule::Plain,
            })
            .collect();
        Ok(SqlCells { names, rules })
    }

    /// None: an identity column takes a value only under `SET IDENTITY_INSERT … ON`, a statement
    /// of its own.
    fn insert_overriding(&self, _: bool) -> &'static str {
        ""
    }

    /// Yes: a `datetimeoffset` literal with its offset after it is that instant, on every
    /// version.
    fn zoned_literal(&self, _: &ServerFacts) -> Support {
        Fact::Known(())
    }

    /// None: a value is of its column's type, and the driver never says a class.
    fn class_literal(&self, _: StorageClass, _: &str) -> Option<String> {
        None
    }

    /// None: a value is of its column's type.
    fn literal_class(&self, _: Kind, _: &str) -> Option<StorageClass> {
        None
    }
}

/// The digits of a year SQL Server reads in a date: four (`0001` to `9999`).
const MSSQL_YEAR_DIGITS: std::ops::RangeInclusive<usize> = 4..=4;

/// The digits of a second `datetime2` and `datetimeoffset` keep when the type says none.
const MSSQL_FRACTION_DIGITS: u32 = 7;

/// Whether a value typed into a cell is a value of its column on SQL Server, in the form a
/// result shows it.
struct MssqlInput;

impl InputRules for MssqlInput {
    /// `tinyint` 0 to 255, `smallint`, `int` and `bigint` by their widths.
    fn integer(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let ty = TypeName::read(&c.column.type_name);
        let digits = input::whole_digits(s)?;
        let range: Option<(i128, i128)> = match ty.name.as_str() {
            "tinyint" => Some((0, 255)),
            "smallint" => Some((i16::MIN.into(), i16::MAX.into())),
            "int" => Some((i32::MIN.into(), i32::MAX.into())),
            "bigint" => Some((i64::MIN.into(), i64::MAX.into())),
            _ => None,
        };
        input::whole_in(s, digits, range, &c.column.type_name)
    }

    /// `decimal` and `numeric` by their precision and scale (18 and 0 when the type says none).
    fn decimal(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let mut ty = TypeName::read(&c.column.type_name);
        let (_, int, frac) = input::plain_decimal(s).ok_or(Invalid::NotNumber)?;
        if !matches!(ty.name.as_str(), "decimal" | "numeric") {
            return Ok(());
        }
        if ty.args.is_empty() {
            ty.args = vec![18, 0];
        }
        input::decimal_digits(&ty, int, frac)
    }

    /// `real` and `float(n)` up to 24 are single precision, any other `float` double; the
    /// number must be held as typed.
    fn float(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let ty = TypeName::read(&c.column.type_name);
        let type_name = &c.column.type_name;
        input::float_form(s)?;
        let single = match (ty.name.as_str(), &ty.args[..]) {
            ("real", _) => true,
            ("float", [n]) => *n <= 24,
            _ => false,
        };
        let (_, stored) = input::float_read(s, single, type_name)?;
        if input::digits_of(s).is_none() || input::digits_of(s) != input::digits_of(&stored) {
            return Err(Invalid::Rounded { type_name: type_name.to_string(), stored: input::plain_float(&stored) });
        }
        Ok(())
    }

    /// `YYYY-MM-DD`, years 1 to 9999.
    fn date(&self, s: &str) -> Result<(), Invalid> {
        input::ymd(s, false, MSSQL_YEAR_DIGITS, false).then_some(()).ok_or(Invalid::NotDate)
    }

    /// `YYYY-MM-DD HH:MM:SS[.f]`, at most as many digits of a second as the type keeps, and for
    /// a type with a time zone (`datetimeoffset`) its offset after it.
    fn timestamp(&self, c: &TableColumn, zoned: bool, s: &str) -> Result<(), Invalid> {
        let ty = TypeName::read(&c.column.type_name);
        let (date, rest) = s.split_once(' ').ok_or(Invalid::NotTimestamp)?;
        let (time, offset) = input::split_offset(rest);
        let offset_ok = match offset {
            Some(o) => zoned && input::utc_offset(o),
            None => !zoned,
        };
        if !offset_ok || !input::ymd(date, false, MSSQL_YEAR_DIGITS, false) {
            return Err(Invalid::NotTimestamp);
        }
        input::hms(time, input::fraction_digits(&ty, MSSQL_FRACTION_DIGITS), false).ok_or(Invalid::NotTimestamp)?
    }

    /// `0x` and upper-case hexadecimal digits in pairs, no more bytes than `binary(n)` and
    /// `varbinary(n)` hold (a type of the user's over one too): the server would cut the others
    /// away under `ANSI_WARNINGS OFF`, and refuse the statement otherwise.
    fn bytes(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let hex = s.strip_prefix("0x").filter(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F')));
        let hex = hex.filter(|h| h.len() % 2 == 0).ok_or(Invalid::NotBytes { form: BytesForm::ZeroX })?;
        let ty = checked_type(c);
        match ty.args[..] {
            [max] if matches!(ty.name.as_str(), "binary" | "varbinary") && hex.len() / 2 > max as usize => {
                Err(Invalid::BytesTooLong { max })
            }
            _ => Ok(()),
        }
    }

    /// Never a kind of SQL Server's values (`bit` is a boolean).
    fn bits(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotBits { form: BitsForm::Digits })
    }

    /// No trailing blanks in a fixed-length type (they are padding there) and no longer than the
    /// type. In a type of a code page (`char`, `varchar`, `text`, or a type of the user's over
    /// one) only the characters the column's code page gives back unchanged ([`CodePage`]): the
    /// server stores one it lacks as `?` or as a character like it, and says nothing. Where the
    /// code page is not known, ASCII alone. There `char(n)` and `varchar(n)` hold `n` bytes of
    /// the code page; `nchar(n)` and `nvarchar(n)` hold `n` UTF-16 code units ([`units`]). A type
    /// of the user's is checked as the type it is over.
    fn text(&self, c: &TableColumn, s: &str) -> Result<(), Invalid> {
        let ty = checked_type(c);
        let Some(page) = code_page(c, &ty) else {
            if input::fixed_text(&ty) && s.ends_with(' ') {
                return Err(Invalid::TrailingSpaces);
            }
            return units(&ty, s);
        };
        let bytes = page.bytes(s).map_err(|character| match page.number() {
            Some(code_page) => Invalid::NotInCodePage { character, code_page },
            None => Invalid::CodePage,
        })?;
        if input::fixed_text(&ty) && s.ends_with(' ') {
            return Err(Invalid::TrailingSpaces);
        }
        match ty.args[..] {
            // Longer than the type: in characters where each takes one byte.
            [max] if matches!(ty.name.as_str(), "char" | "varchar") && bytes > max as usize => {
                Err(if bytes == s.chars().count() { Invalid::TooLong { max } } else { Invalid::TooManyBytes { max } })
            }
            _ => Ok(()),
        }
    }

    /// Left to the server.
    fn other(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Ok(())
    }

    /// Never a kind of SQL Server's values: it has no type of a span of time.
    /// Whole numbers and floats by value; a `decimal`, `numeric` or `money` by value (it stores
    /// every value with its scale).
    fn same_value(&self, c: &TableColumn, typed: &str, read: &str) -> bool {
        match c.kind {
            ValueKind::Integer => input::same_whole(typed, read),
            ValueKind::Float => input::same_float(typed, read),
            ValueKind::Decimal => input::same_decimal(typed, read, true),
            _ => false,
        }
    }

    fn interval(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotTime)
    }
}

/// Whether the text of a `char`, `varchar` or `text` column of code page `code_page` (when
/// known), which the driver's library decodes with `table` (when it has one), is read whole
/// whatever its characters: the code page has a table read from the server, which the driver
/// decodes its bytes with ([`mssql_decode`]), or `table` agrees with the server's code page
/// ([`CodePage::decoded_with`]). Otherwise a value is read whole only while it is all ASCII
/// ([`ColumnMeta::ascii_whole_only`]).
pub fn mssql_text_read_whole(table: Option<&'static encoding_rs::Encoding>, code_page: Option<u32>) -> bool {
    code_page.and_then(code_page::server_table).is_some()
        || table.is_some_and(|table| CodePage::decoded_with(table).read_whole())
}

/// The text of `bytes` held in a `char`, `varchar` or `text` column of code page `code_page`,
/// with the table read from the server for that code page (936, 950, 437 and 850): `None` when
/// the server defines no character for some of the bytes (it reads them as `?`), or when the
/// code page has no such table.
pub fn mssql_decode(code_page: u32, bytes: &[u8]) -> Option<String> {
    code_page::server_table(code_page)?.decode(bytes)
}

/// Column `c`'s type as a typed value is checked against it: for a type of the user's, the type
/// it is over ([`crate::driver::structure::StructureColumn::base_type`]), which holds its length.
fn checked_type(c: &TableColumn) -> TypeName {
    TypeName::read(c.column.base_type.as_deref().unwrap_or(&c.column.type_name))
}

/// Text no longer than `nchar(n)` and `nvarchar(n)` (`sysname` too, an `nvarchar(128)`) hold:
/// `n` UTF-16 code units, two for a character outside the Basic Multilingual Plane (an emoji).
/// The server would cut the rest away under `ANSI_WARNINGS OFF`, and refuse the statement
/// otherwise.
fn units(ty: &TypeName, s: &str) -> Result<(), Invalid> {
    let [max] = ty.args[..] else { return Ok(()) };
    if !matches!(ty.name.as_str(), "nchar" | "nvarchar" | "sysname") {
        return Ok(());
    }
    let units = s.encode_utf16().count();
    if units <= max as usize {
        return Ok(());
    }
    Err(if units == s.chars().count() { Invalid::TooLong { max } } else { Invalid::TooManyUnits { max } })
}

/// The code page column `c` keeps its text in: the one its structure names (for a type of the
/// user's over `char` or `varchar` too), else one not known for `char`, `varchar` and `text`.
/// `None` for a Unicode type (`nchar`, `nvarchar`, `ntext`) and any other.
fn code_page(c: &TableColumn, ty: &TypeName) -> Option<CodePage> {
    match c.column.collation.as_ref().and_then(|k| k.charset.as_deref()) {
        Some(number) => Some(CodePage::numbered(number)),
        None if matches!(ty.name.as_str(), "char" | "varchar" | "text") => Some(CodePage::Ascii),
        None => None,
    }
}

/// How SQL Server's DDL is shown: a view's, a procedure's, a function's and a trigger's text as
/// the server keeps it, a table's statements written from the catalogue, each followed by `GO`.
struct MssqlDdl;

impl DdlRules for MssqlDdl {
    /// Its table's: the table's DDL writes its indexes (one that keeps a constraint is the
    /// table's own), and an index's name is its table's alone.
    fn index_ddl(&self) -> DdlOfIndex {
        DdlOfIndex::Table
    }

    /// As read: every session of the app reads text under `QUOTED_IDENTIFIER ON`; a module made
    /// under other settings says so in a comment before its text.
    fn to_console(&self) -> DdlToConsole {
        DdlToConsole::AsRead
    }

    /// Brackets or double quotes (every session reads text under `QUOTED_IDENTIFIER ON`), with a
    /// schema between a database and a name.
    fn typed_name(&self) -> TypedName {
        TypedName::Brackets
    }

    /// Never hidden: the driver says that the text is not given, whatever the reason.
    fn routines_shown_to(&self) -> RoutinesShownTo {
        RoutinesShownTo::NeverHidden
    }
}

/// How SQL Server's catalogue names what a result reads.
struct MssqlCatalogue;

impl CatalogueRules for MssqlCatalogue {
    /// By name: a result's columns say no table's number.
    fn result_tables(&self) -> ResultTables {
        ResultTables::ByName
    }

    /// As written.
    fn short_type(&self, ty: &str) -> String {
        ty.to_string()
    }

    /// Not built: a temporal table's `HIDDEN` period columns, which `SELECT *` leaves out, are
    /// not named by a read.
    fn invisible(&self) -> Fact<()> {
        Fact::No(Why::NotBuilt)
    }

    /// Yes: the key read takes every foreign key the user can see from `sys.foreign_keys`, its
    /// target by id (`referenced_object_id`, a table the user cannot see too), and whether it is
    /// disabled or not trusted.
    fn links(&self) -> Fact<()> {
        Fact::Known(())
    }

    /// `sys.dm_exec_describe_first_result_set` in browse mode names them only then.
    fn origins_of_one_table_only(&self) -> bool {
        true
    }

    /// Relational tables.
    fn object_terms(&self) -> ObjectTerms {
        ObjectTerms::Tables
    }
}

/// How SQL Server orders and pages a table's rows.
struct MssqlSort;

impl SortRules for MssqlSort {
    /// Yes: NULL sorts as smaller than any value.
    fn nulls_low(&self) -> bool {
        true
    }

    /// A `CASE` that puts NULLs first or last, then the column: the server has no `NULLS
    /// FIRST`.
    fn nulls_key(&self, col: &str, dir: &str, n: Nulls) -> String {
        match n {
            Nulls::First => format!("CASE WHEN {col} IS NULL THEN 0 ELSE 1 END, {col} {dir}"),
            Nulls::Last => format!("CASE WHEN {col} IS NULL THEN 1 ELSE 0 END, {col} {dir}"),
        }
    }

    /// No: the server has no such syntax.
    fn typed_nulls(&self) -> bool {
        false
    }

    /// Exactly: whether names that differ in case are the same column is the database's
    /// collation's, which the app does not read yet.
    fn names(&self) -> NameMatch {
        NameMatch::Exact
    }

    /// `OFFSET m ROWS`, then `FETCH NEXT n ROWS ONLY` for a limit (T-SQL has no `LIMIT`). The
    /// server takes them only after an `ORDER BY`: a statement that sorts nothing is given
    /// `ORDER BY (SELECT NULL)`, which keeps the rows in no order, as it read them.
    fn cap(&self, sql: &str, limit: Option<u64>, offset: Option<u64>) -> String {
        if limit.is_none() && offset.is_none() {
            return sql.to_string();
        }
        let order = if mssql::ordered(sql) { "" } else { " ORDER BY (SELECT NULL)" };
        let fetch = limit.map_or(String::new(), |n| format!(" FETCH NEXT {n} ROWS ONLY"));
        format!("{sql}{order} OFFSET {} ROWS{fetch}", offset.unwrap_or(0))
    }

    /// Always in brackets: a bare name may be a keyword.
    fn name(&self, lang: Language, name: &str) -> String {
        lang.sql_dialect().expect("SQL engine").force_quote_ident(name)
    }

    /// The names of [`BARE_CALLS`].
    fn bare_call(&self, name: &str) -> bool {
        BARE_CALLS.iter().any(|c| c.eq_ignore_ascii_case(name))
    }
}

/// The words the server reads, written bare, as a value of the moment or of the session rather
/// than as a column of that name.
const BARE_CALLS: [&str; 5] = ["CURRENT_TIMESTAMP", "CURRENT_USER", "SESSION_USER", "SYSTEM_USER", "USER"];

/// How SQL Server's tables are read for an export.
struct MssqlExport;

impl ExportRules for MssqlExport {
    /// Integers, exact decimals (`decimal`, `numeric`) and Unicode text (`nchar`, `nvarchar`),
    /// each of which compares with its literal as its index orders it. Text of a code page
    /// (`char`, `varchar`) is not: compared with a Unicode literal it is converted, and under a
    /// SQL collation (`SQL_Latin1_General_CP1_CI_AS`) converted text sorts otherwise than the
    /// index does. A float rounds, and a date or time is not taken (a `datetime` written as text
    /// is read by the session's date format).
    fn key_kind(&self, c: &ColumnMeta, _: bool) -> Result<Kind, NotKeyset> {
        let ty = base_type(&c.type_name);
        match c.kind {
            ValueKind::Integer => Ok(Kind::Number),
            ValueKind::Decimal if matches!(ty.as_str(), "decimal" | "numeric") => Ok(Kind::Number),
            ValueKind::Text if matches!(ty.as_str(), "nchar" | "nvarchar") => Ok(Kind::Text),
            _ => Err(NotKeyset::Kind(c.name.clone())),
        }
    }

    /// The row compare written out (`k1 > v1 OR (k1 = v1 AND k2 > v2)`): T-SQL has no row
    /// values. `None` when a value is not of its column's kind as written: a number not written
    /// bare, text not written as a Unicode string.
    fn after(&self, names: &[String], values: &[String], kinds: &[Kind]) -> Option<String> {
        let exact = |(v, k): (&String, &Kind)| match k {
            Kind::Number => export::sql_number(v),
            Kind::Text => v.starts_with("N'") && Dialect::Mssql.unquote_literal(v).is_some(),
            _ => false,
        };
        if names.is_empty() || names.len() != values.len() || !values.iter().zip(kinds).all(exact) {
            return None;
        }
        Some(keyset::expanded(names, values))
    }

    /// Always: text comes as the server's characters, a code page's decoded by its collation
    /// (never with a character replaced).
    fn text_read_whole(&self, _: Option<&SessionValues>) -> bool {
        true
    }

    /// Never: the server waits for a reader as long as it takes.
    fn drops_slow_readers(&self) -> bool {
        false
    }
}

/// How SQL Server's filter text is written.
struct MssqlFilter;

static MSSQL_FILTER_SYNTAX: FilterSyntax = FilterSyntax {
    numbers_as_doubles: false,
    zoned_instants: false,
    null_safe: NullSafe::OrNull,
    ilike: false,
    hex_strings: false,
    pg_strings: false,
    // `&`, `|` and `^` bind tighter than a comparison: a level holding one is kept whole.
    loose_ops: true,
    not_caution: false,
    interval_and: false,
    plans_subqueries: false,
    m_bang: false,
    shape: FilterShape::Tokens,
    ci_collations: false,
    bracket_sets: true,
    // `@a` is a variable, `$1` money: neither is a parameter of the filter's.
    unbound_params: false,
    unknown_calls_asked: true,
    bool_words: false,
    iso_dates: true,
};

impl FilterSql for MssqlFilter {
    fn syntax(&self) -> &'static FilterSyntax {
        &MSSQL_FILTER_SYNTAX
    }

    /// The server's own: a character it does not know (a backslash, `?`, a backtick), a
    /// variable without its name, a NUL.
    fn unreadable(&self, text: &str) -> Option<usize> {
        crate::sql::lexer::mssql::unreadable(text)
    }

    /// `N'…'`, `'` doubled (a backslash is an ordinary character); a line break or a NUL as
    /// `NCHAR(n)` joined to the rest with `+`, in parentheses, so that the text stays on one line.
    /// The first part is cast to `nvarchar(max)`: a join of shorter strings is cut at 4,000
    /// characters.
    fn text_literal(&self, _: &Target, s: &str) -> String {
        if !s.contains(LINE_BREAKS) && !s.contains('\0') {
            return ident::mssql::quote_literal(s);
        }
        let mut parts = Vec::new();
        let mut rest = s;
        while let Some(at) = rest.find(['\n', '\r', '\0']) {
            if at > 0 {
                parts.push(ident::mssql::quote_literal(&rest[..at]));
            }
            parts.push(format!("NCHAR({})", u32::from(rest.as_bytes()[at])));
            rest = &rest[at + 1..];
        }
        if !rest.is_empty() {
            parts.push(ident::mssql::quote_literal(rest));
        }
        if let Some(first) = parts.first_mut() {
            *first = format!("CAST({first} AS nvarchar(max))");
        }
        format!("({})", parts.join(" + "))
    }

    /// `0x…`, a binary literal.
    fn bytes_literal(&self, _: &Target, b: &[u8]) -> String {
        format!("0x{}", crate::query::hex(b, true))
    }

    /// `a = v`, and `(a <> v OR a IS NULL)` for the inequality, which every version reads (`IS
    /// [NOT] DISTINCT FROM` came with SQL Server 2022).
    fn null_safe(&self, col: &str, lit: &str, negated: bool) -> String {
        match (negated, lit == "NULL") {
            (false, true) => format!("{col} IS NULL"),
            (true, true) => format!("{col} IS NOT NULL"),
            (false, false) => format!("{col} = {lit}"),
            (true, false) => format!("({col} <> {lit} OR {col} IS NULL)"),
        }
    }

    /// `LIKE`, whose case is the column's collation's (most compare without case); without
    /// case, `LOWER(…) LIKE LOWER(…)`. A `[` of the pattern is escaped too: T-SQL reads it as
    /// the start of a set of characters.
    fn like(&self, t: &Target, c: &Like<'_>) -> Result<String, RenderError> {
        let p = self.text_literal(t, &bracket_escaped(c.pattern, c.escape));
        let e = ident::mssql::quote_literal(&c.escape.to_string());
        let col = MssqlSort.name(Language::Sql(t.dialect), c.col);
        let not = if c.negated { "NOT " } else { "" };
        Ok(match c.case {
            CaseMode::Server => format!("{col} {not}LIKE {p} ESCAPE {e}"),
            CaseMode::Insensitive => format!("LOWER({col}) {not}LIKE LOWER({p}) ESCAPE {e}"),
        })
    }

    /// Numbers, text of the types that compare (not `text`, `ntext`, `xml`), bytes (`binary`,
    /// `varbinary`; not `image` nor a CLR type), dates and times, with an order; bits and
    /// `uniqueidentifier` for equality alone. A `sql_variant` compares by the kind of its value
    /// first, which a literal does not choose.
    fn compares(&self, m: &ColumnMeta, _: bool) -> Result<Compares, NoEquality> {
        let ty = base_type(&m.type_name);
        match m.kind {
            ValueKind::Integer
            | ValueKind::Decimal
            | ValueKind::Float
            | ValueKind::Date
            | ValueKind::Time
            | ValueKind::Timestamp
            | ValueKind::TimestampTz => Ok(Compares::Order),
            ValueKind::Bool => Ok(Compares::Equality),
            ValueKind::Text if matches!(ty.as_str(), "text" | "ntext" | "xml") => Err(NoEquality),
            ValueKind::Text => Ok(Compares::Order),
            ValueKind::Bytes if matches!(ty.as_str(), "binary" | "varbinary") => Ok(Compares::Order),
            ValueKind::Other if ty == "uniqueidentifier" => Ok(Compares::Equality),
            _ => Err(NoEquality),
        }
    }

    /// Every value measured in bytes (`DATALENGTH`), sent only when it is at most
    /// [`GROUP_PREVIEW`] bytes long; the rows counted as `bigint`.
    fn group_parts(&self, _: &ColumnMeta, quoted: &str) -> GroupParts {
        let c = quoted;
        let len = format!("DATALENGTH({c})");
        GroupParts {
            preview: format!("CASE WHEN {len} <= {GROUP_PREVIEW} THEN {c} END"),
            length: len,
            count: "COUNT_BIG(*)",
        }
    }

    /// Always: a Unicode string holds every character.
    fn plain_text(&self, _: Option<&SessionValues>) -> bool {
        true
    }

    fn keywords(&self) -> &'static [&'static str] {
        MSSQL_CONDITION_KEYWORDS
    }

    /// None: no read names a column `SELECT *` leaves out ([`CatalogueRules::invisible`]).
    fn catalogue_meta(&self, _: &str, _: &str) -> Option<ColumnMeta> {
        None
    }

    /// Never: the server has no time zone of a session's.
    fn catalogue_zoned(&self, _: &str) -> bool {
        false
    }

    /// By the catalogue type: numbers (a bit too: it takes `1` and `0`), text, bytes; dates
    /// and the rest [`ColumnKind::Other`], whose values are written as strings the server
    /// converts.
    fn catalogue_kind(&self, type_name: &str) -> ColumnKind {
        match base_type(type_name).as_str() {
            "tinyint" | "smallint" | "int" | "bigint" | "bit" | "decimal" | "numeric" | "money" | "smallmoney"
            | "float" | "real" => ColumnKind::Number,
            "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "sysname" => ColumnKind::Text,
            "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => ColumnKind::Bytes,
            _ => ColumnKind::Other,
        }
    }
}

/// Pattern `p` (escaped with `escape`) with each `[` it holds unescaped escaped too: in T-SQL a
/// `[` starts a set of characters (`[a-c]`).
fn bracket_escaped(p: &str, escape: char) -> String {
    let mut out = String::with_capacity(p.len());
    let mut chars = p.chars();
    while let Some(c) = chars.next() {
        if c == escape {
            out.push(c);
            out.extend(chars.next());
        } else {
            if c == '[' {
                out.push(escape);
            }
            out.push(c);
        }
    }
    out
}

/// The keywords a condition is written with on SQL Server, sorted ([`FilterSql::keywords`]).
const MSSQL_CONDITION_KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "AS",
    "BETWEEN",
    "CASE",
    "CAST",
    "COLLATE",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "ELSE",
    "END",
    "ESCAPE",
    "EXISTS",
    "FROM",
    "IN",
    "IS",
    "LIKE",
    "NOT",
    "NULL",
    "OR",
    "SESSION_USER",
    "SOME",
    "SYSTEM_USER",
    "THEN",
    "USER",
    "WHEN",
];
