//! MongoDB's row of the registry. A profile reaches a standalone server, replica set, or Atlas
//! cluster over `OP_MSG`. What the app does not do on MongoDB yet says so ([`Why::NotBuilt`]);
//! what the engine has no such thing for says that ([`Why::NotOnEngine`]).
//!
//! Read-only profiles open on MongoDB only when the connection's role check proves the account
//! can write nothing ([`ReadOnlyProof::Confirmed`]), with the JSON command classifier as the
//! second guard.

use super::{
    CancelRules, CatalogueRules, CountInTx, EngineId, EngineSpec, Fact, FilterCalls, FormFields, InputRules, NameMatch,
    ObjectTerms, OpenVerdict, OwnValues, PresetSettings, READ_ONLY_NOT_PROVEN, ReadOnlyProof, ResultTables, RiskRules,
    ServerFacts, SessionRules, SortRules, Support, TextRules, Transport, TxRules, TxStatement, TxVerdict, ValueRules,
    Why,
};
use crate::driver::{Hierarchy, ReadIn, ServerMessage, SessionRole, StorageClass, ValueKind};
use crate::edit::{BitsForm, BytesForm, Invalid, TableColumn};
use crate::export::{self, Kind, NotWhole, Refused, SqlCells, SqlColumn};
use crate::profile::dsn::Scheme;
use crate::profile::session::Wait;
use crate::query::Nulls;
use crate::sql::dialect::{DollarQuotes, Language};
use crate::sql::risk::Classifier;
use crate::sql::risk::mysql::Judged;
use std::time::Duration;

pub static SPEC: EngineSpec = EngineSpec {
    id: EngineId::MongoDb,
    key: "mongodb",
    aliases: &["mongo"],
    family: &[EngineId::MongoDb],
    url_schemes: &["mongodb"],
    transport: Transport::Network { scheme: Scheme::MongoDb, ssh: true },
    preset_key: "",
    form_key: "mongodb",
    hierarchy: Hierarchy::SchemaOnly,
    language: Language::Mongo,
    form: MONGO_FORM,
    text: &MongoText,
    risk: &MongoRisk,
    tx: &MongoTx,
    session: &MongoSession,
    cancel: &MongoCancel,
    values: &MongoValues,
    export: Fact::No(Why::NotBuilt),
    edit: Fact::No(Why::NotBuilt),
    catalogue: &MongoCatalogue,
    ddl: Fact::No(Why::NotBuilt),
    sort: &MongoSort,
    filter: Fact::No(Why::NotBuilt),
    plan: Fact::No(Why::NotBuilt),
    monitor: Fact::No(Why::NotBuilt),
};

/// The engine-only fields of the profile form: none (no statement cache, no server public key,
/// and no Startup SQL).
const MONGO_FORM: FormFields =
    FormFields { statement_cache: false, server_key: false, startup_sql: false, mongo_uri: true };

/// How MongoDB's command text is read.
struct MongoText;

impl TextRules for MongoText {
    /// Never: MongoDB commands are JSON documents; `$` prefixes operators (`$match`, `$gt`).
    fn dollar_quotes(&self, _: &ServerFacts) -> DollarQuotes {
        DollarQuotes::NotRead
    }

    /// Not located: MongoDB command errors do not carry a byte offset into the JSON command.
    fn error_offset(&self, _: &str, _: &ServerMessage) -> Option<(usize, Option<usize>)> {
        None
    }
}

/// How MongoDB's JSON command documents are judged ([`crate::mongo::risk`]).
struct MongoRisk;

impl RiskRules for MongoRisk {
    fn new_classifier(&self, _: Language, _: Judged) -> Classifier {
        Classifier::Mongo
    }

    /// No: MongoDB has no SQL function allowlist.
    fn read_only_calls(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// No: MongoDB has no SQL extensions.
    fn read_only_extensions(&self) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// Never: MongoDB results are not checked for a SQL session text style.
    fn rerun_style(&self, _: &str) -> Option<bool> {
        None
    }

    /// None either way: MongoDB does not use SQL filter expressions.
    fn filter_calls(&self) -> FilterCalls {
        FilterCalls { allowed: &[], refused: &[] }
    }

    /// Never: no list of SQL built-ins depends on the server's version.
    fn newer_builtins_unqualified(&self, _: &ServerFacts) -> bool {
        false
    }

    /// Never: no sibling engine runs it.
    fn refuses_m_bang(&self, _: Judged) -> bool {
        false
    }

    /// Never: MongoDB has no SQL stored functions.
    fn stored_call_hint(&self, _: Judged, _: &str) -> bool {
        false
    }
}

/// How long a session may take to abort an idle transaction once transactions are supported.
const TX_ROLLBACK_ANSWER_WAIT: Duration = Duration::from_secs(10);

/// How MongoDB's commands stand to transactions.
struct MongoTx;

impl TxRules for MongoTx {
    /// Nothing is refused, asked about or noted: manual transactions are not built in Phase 1.
    fn statement(&self, _: &TxStatement) -> TxVerdict {
        TxVerdict::default()
    }

    fn rollback_wait(&self) -> Duration {
        TX_ROLLBACK_ANSWER_WAIT
    }

    /// Always: a limit is for the command alone.
    fn count_in_tx(&self) -> CountInTx {
        CountInTx::Limited
    }

    /// No: MongoDB reads do not hold row locks across a transaction.
    fn reads_lock_rows(&self) -> bool {
        false
    }

    /// Not yet built (Phase 3 replica-set transactions).
    fn manual_commit(&self) -> Support {
        Fact::No(Why::NotBuilt)
    }
}

/// What MongoDB's sessions may be given.
struct MongoSession;

impl SessionRules for MongoSession {
    /// None: MongoDB has no per-session idle transaction limit setting.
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
        &MONGO_SETTINGS
    }

    /// MongoDB commands are request-response without a held SQL cursor locking the connection.
    fn peek_on_own_session(&self) -> bool {
        false
    }

    /// No setting of a MongoDB session changes how BSON values are shown.
    fn own_session_values(&self) -> OwnValues {
        OwnValues::Always
    }
}

/// The settings of MongoDB's presets the app reads: none (MongoDB has no Startup SQL presets).
static MONGO_SETTINGS: PresetSettings = PresetSettings { idle: &[], lock_waits: &[], wait: mongo_wait };

fn mongo_wait(_: &str) -> Wait {
    Wait::Unknown
}

/// How MongoDB stops a running command (`killOp` + `maxTimeMS`).
struct MongoCancel;

impl CancelRules for MongoCancel {
    /// Always: a running command can be stopped with `killOp` and bounded with `maxTimeMS`.
    fn server_cancel(&self, _: &ServerFacts) -> Support {
        Fact::Known(())
    }
}

/// How MongoDB's values are typed and shown.
struct MongoValues;

impl ValueRules for MongoValues {
    fn input(&self) -> &'static dyn InputRules {
        &MongoInput
    }

    /// Never: BSON dates are UTC instants, not formatted in a session time zone.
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

    /// JSON fallback; MongoDB results are never exported as SQL (`sql_cells` refuses).
    fn literal(&self, kind: Kind, v: Option<&str>) -> String {
        match v {
            None => "null".to_string(),
            Some(v) if export::bare(kind, v) => v.to_string(),
            Some(v) => serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\"")),
        }
    }

    /// Refused: MongoDB is not an SQL engine, so result cells cannot be copied as SQL literals.
    fn sql_cells(&self, columns: &[SqlColumn], _: &ReadIn, _: Option<&str>) -> Result<SqlCells, Refused> {
        Err(Refused { column: columns.first().map_or("", |c| c.name).to_string(), why: NotWhole::ReadElsewhere })
    }

    /// None: MongoDB has no SQL `INSERT ... OVERRIDING` clause.
    fn insert_overriding(&self, _: bool) -> &'static str {
        ""
    }

    /// No: MongoDB is not an SQL engine and has no SQL timestamp-with-zone literal syntax.
    fn zoned_literal(&self, _: &ServerFacts) -> Support {
        Fact::No(Why::NotOnEngine)
    }

    /// None: MongoDB does not report SQLite storage classes.
    fn class_literal(&self, _: StorageClass, _: &str) -> Option<String> {
        None
    }

    /// None: MongoDB does not report SQLite storage classes.
    fn literal_class(&self, _: Kind, _: &str) -> Option<StorageClass> {
        None
    }
}

/// Placeholder typed-cell input checks; SQL cell edits are not built on MongoDB (`edit: NotBuilt`).
struct MongoInput;

impl InputRules for MongoInput {
    fn integer(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotNumber)
    }

    fn decimal(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotNumber)
    }

    fn float(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotNumber)
    }

    fn date(&self, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotDate)
    }

    fn timestamp(&self, _: &TableColumn, _: bool, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotTimestamp)
    }

    fn bytes(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotBytes { form: BytesForm::ZeroX })
    }

    fn bits(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotBits { form: BitsForm::Digits })
    }

    fn text(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Ok(())
    }

    fn other(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Ok(())
    }

    fn interval(&self, _: &TableColumn, _: &str) -> Result<(), Invalid> {
        Err(Invalid::NotTime)
    }

    fn same_value(&self, _: &TableColumn, _: &str, _: &str) -> bool {
        false
    }
}

/// How MongoDB's catalogue names what a result reads.
struct MongoCatalogue;

impl CatalogueRules for MongoCatalogue {
    /// By name: a collection is named by its database and collection name.
    fn result_tables(&self) -> ResultTables {
        ResultTables::ByName
    }

    /// As written.
    fn short_type(&self, ty: &str) -> String {
        ty.to_string()
    }

    /// No: MongoDB has no SQL `INVISIBLE` columns.
    fn invisible(&self) -> Fact<()> {
        Fact::No(Why::NotOnEngine)
    }

    /// No: MongoDB has no foreign-key catalogue.
    fn links(&self) -> Fact<()> {
        Fact::No(Why::NotOnEngine)
    }

    /// Each field stands on its own without SQL single-table browse-mode restrictions.
    fn origins_of_one_table_only(&self) -> bool {
        false
    }

    /// The explorer shows `Collections` instead of `Tables`.
    fn object_terms(&self) -> ObjectTerms {
        ObjectTerms::Collections
    }
}

/// How MongoDB orders results (SQL sort bar is not built in Phase 1).
struct MongoSort;

impl SortRules for MongoSort {
    /// Yes: BSON `null` / missing sorts before numbers, strings, objects and arrays.
    fn nulls_low(&self) -> bool {
        true
    }

    fn nulls_key(&self, col: &str, dir: &str, _: Nulls) -> String {
        format!("{col} {dir}")
    }

    /// No: MongoDB has no SQL `NULLS FIRST` / `NULLS LAST` syntax.
    fn typed_nulls(&self) -> bool {
        false
    }

    /// Field names are case-sensitive in BSON.
    fn names(&self) -> NameMatch {
        NameMatch::Exact
    }

    fn cap(&self, sql: &str, _: Option<u64>, _: Option<u64>) -> String {
        sql.to_string()
    }

    fn name(&self, _: Language, name: &str) -> String {
        name.to_string()
    }

    fn bare_call(&self, _: &str) -> bool {
        false
    }
}
