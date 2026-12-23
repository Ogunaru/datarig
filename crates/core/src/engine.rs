//! Engine identity: the engines by name ([`EngineId`]), what a profile's driver name expects
//! before a server answered ([`Expected`], from [`expected`], the one reader of driver names),
//! what one connection found its server to be ([`ServerFacts`], each answer a [`Fact`] with a
//! [`Why`] when it is not known), what is fixed per engine ([`EngineSpec`], one row per
//! engine in the registry [`EngineId::spec`], with the rules its text and statements are read
//! and judged by, its statements stand to a transaction by and its sessions are given and open
//! by) and what the app knows of a tab's server ([`Rules`]).
//!
//! `id`, `why`, `facts` and `session` are plain vocabulary: they import nothing else of this
//! crate; `tx` imports only the risk of a statement.

mod facts;
mod id;
mod mariadb;
mod mongodb;
mod monitor;
mod mysql;
pub mod mysql_family;
mod postgres;
mod rules;
mod session;
mod spec;
mod sqlite;
mod sqlserver;
mod tx;
mod why;

pub use facts::{
    EngineFacts, Fact, MongoFacts, MssqlFacts, MyFacts, PgFacts, PingIdentity, Provider, ServerFacts, SqliteFacts,
    Support, Topology, Version,
};
pub use id::{EngineId, Expected};
pub use mariadb::MARIADB_MONITOR;
pub use mysql_family::{MYSQL_FILTER_CALLS, MYSQL_REFUSED_CALLS};
pub use postgres::{PG_FILTER_CALLS, PG_REFUSED_CALLS};
pub use postgres::{PG_PLAN, TX_ROLLBACK_ANSWER_WAIT};
pub use rules::{Rules, UNBOUND_TAB_DIALECT, UNBOUND_TAB_PLAN, sessions_may_differ};
pub use session::{OpenVerdict, READ_ONLY_NOT_PROVEN, ReadOnlyProof};
pub use spec::{
    ApplierName, CancelRules, CatalogueRules, ChannelWords, Charts, DdlOfIndex, DdlRules, DdlToConsole, EditRules,
    EngineSpec, ExportRules, FilterCalls, FilterShape, FilterSql, FilterSyntax, FormFields, GroupParts, InputRules,
    LagBytes, LastMessage, Like, MonitorRules, MonitorTerms, NameMatch, NullSafe, ObjectTerms, OwnValues, PlanRules,
    PresetSettings, ReceiverName, ReplicaWho, ReplicationTerms, ResultTables, RiskRules, RoleWords, Routes,
    RoutinesShownTo, SessionIdName, SessionRules, SortRules, TextRules, Transport, TxRules, TypedName, ValueRules,
    VersionLine, WaitsAsked,
};
pub use sqlserver::{mssql_decode, mssql_text_read_whole};
pub use tx::{CountInTx, DdlLock, TxAsk, TxNote, TxRefusal, TxStatement, TxVerdict};
pub use why::{Feature, Why};

use crate::driver::{EditFormat, ExplainFormat, Hierarchy};
use crate::profile::dsn::Scheme;
use crate::profile::session::Dbms;
use crate::sql::dialect::Language;

/// The engines a MySQL or MariaDB profile may reach.
const MYSQL_FAMILY: &[EngineId] = &[EngineId::MySql, EngineId::MariaDb];

/// The URL form, port and TLS names the profile form keeps for a driver name no engine serves.
pub const LEGACY_FORM_SCHEME: Scheme = Scheme::Postgres;

/// The engine-only fields the profile form shows for a driver name no engine serves: those of
/// the URL form it keeps ([`LEGACY_FORM_SCHEME`]).
pub const LEGACY_FORM_FIELDS: FormFields =
    FormFields { statement_cache: true, server_key: false, startup_sql: true, mongo_uri: false };

impl EngineId {
    /// Every engine, in registry order.
    pub const ALL: &'static [EngineId] = &[
        EngineId::Postgres,
        EngineId::MySql,
        EngineId::MariaDb,
        EngineId::Sqlite,
        EngineId::SqlServer,
        EngineId::MongoDb,
    ];

    /// The engine's row of the registry.
    pub fn spec(self) -> &'static EngineSpec {
        match self {
            EngineId::Postgres => &postgres::SPEC,
            EngineId::MySql => &mysql::SPEC,
            EngineId::MariaDb => &mariadb::SPEC,
            EngineId::Sqlite => &sqlite::SPEC,
            EngineId::SqlServer => &sqlserver::SPEC,
            EngineId::MongoDb => &mongodb::SPEC,
        }
    }
}

/// What a profile's driver name expects: the engine whose key or alias it is (ASCII case
/// ignored), named in its family when several engines may answer; [`Expected::Unknown`] with the name
/// as written when no engine serves it.
pub fn expected(driver: &str) -> Expected {
    let named = |spec: &EngineSpec| {
        spec.key.eq_ignore_ascii_case(driver) || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(driver))
    };
    match EngineId::ALL.iter().map(|id| id.spec()).find(|spec| named(spec)) {
        Some(spec) => match spec.family {
            [_] => Expected::One(spec.id),
            family => Expected::Family { named: spec.id, family },
        },
        None => Expected::Unknown(driver.to_string()),
    }
}

/// The plan format the server of `f` gives, as the plan rules of the engine its greeting names
/// answer ([`PlanRules`]): a MySQL-family server's greeting decides, whichever engine its
/// version line names, as it decides its edits; an engine that gives no plan the app reads
/// answers why.
pub fn plan_of(f: &ServerFacts) -> Fact<ExplainFormat> {
    let engine = match &f.detail {
        EngineFacts::MySql(my) | EngineFacts::MariaDb(my) => my.greeting,
        EngineFacts::Postgres(_) => EngineId::Postgres,
        EngineFacts::Sqlite(_) => EngineId::Sqlite,
        EngineFacts::SqlServer(_) => EngineId::SqlServer,
        EngineFacts::MongoDb(_) => EngineId::MongoDb,
    };
    match &engine.spec().plan {
        Fact::Known(rules) => rules.format(f),
        Fact::No(why) => Fact::No(why.clone()),
        Fact::Unknown(why) => Fact::Unknown(why.clone()),
    }
}

/// The plan format asked of a server of engine `e` before it said what it is
/// ([`PlanRules::before_facts`]); `None` on an engine that gives no plan the app reads.
pub fn plan_before_facts(e: EngineId) -> Option<ExplainFormat> {
    match &e.spec().plan {
        Fact::Known(rules) => Some(rules.before_facts()),
        Fact::No(_) | Fact::Unknown(_) => None,
    }
}

/// The plan format and the edits a session on the server of `f` says its server gives and
/// takes, which the app records for the session's profile (`None` of either: none the app
/// reads), as the rules of the engine the server's greeting names answer ([`plan_of`],
/// [`EditRules::writer`]), whichever engine its version line names; `None` on an engine whose
/// sessions say no word, where the driver's answer before any server answered holds
/// (PostgreSQL: its servers all give its plan and take its edits; SQLite: the library compiled
/// in is the one every session reaches; SQL Server and MongoDB: no per-session negotiation).
pub fn said_words(f: &ServerFacts) -> Option<(Option<ExplainFormat>, Option<EditFormat>)> {
    let greeting = match &f.detail {
        EngineFacts::MySql(my) | EngineFacts::MariaDb(my) => my.greeting,
        EngineFacts::Postgres(_)
        | EngineFacts::Sqlite(_)
        | EngineFacts::SqlServer(_)
        | EngineFacts::MongoDb(_) => return None,
    };
    let explain = match plan_of(f) {
        Fact::Known(format) => Some(format),
        Fact::No(_) | Fact::Unknown(_) => None,
    };
    // The family's edit rules of the greeting's engine (MySQL's for a greeting of no engine of
    // the family).
    let edits = match greeting {
        EngineId::MariaDb => EngineId::MariaDb,
        EngineId::MySql | EngineId::Postgres | EngineId::Sqlite | EngineId::SqlServer | EngineId::MongoDb => {
            EngineId::MySql
        }
    };
    let edit = match &edits.spec().edit {
        Fact::Known(rules) => match rules.writer(f) {
            Fact::Known(format) => Some(format),
            Fact::No(_) | Fact::Unknown(_) => None,
        },
        Fact::No(_) | Fact::Unknown(_) => None,
    };
    Some((explain, edit))
}

impl Expected {
    /// The row that decides what a profile shows and applies before connect: the engine its
    /// name names, of a family too (the server still decides which engine answers).
    fn spec(&self) -> Option<&'static EngineSpec> {
        match self {
            Expected::One(id) | Expected::Family { named: id, .. } => Some(id.spec()),
            Expected::Unknown(_) => None,
        }
    }

    /// The URL form, default port and TLS names of the profile form.
    pub fn form_scheme(&self) -> Scheme {
        match self.spec().map(|s| s.transport) {
            Some(Transport::Network { scheme, .. }) => scheme,
            Some(Transport::File) | None => LEGACY_FORM_SCHEME,
        }
    }

    /// Whether a profile of the name opens a database file, not a server (a file engine's:
    /// one path, no host, port, user, password, TLS or tunnel).
    pub fn opens_file(&self) -> bool {
        matches!(self.spec().map(|s| s.transport), Some(Transport::File))
    }

    /// Whether the environment's read-only functions apply to the profile before a server
    /// answered ([`RiskRules::read_only_calls`] of the engine whose form and presets it
    /// shows); not on a name no engine serves.
    pub fn read_only_calls(&self) -> Support {
        self.spec().map_or(Fact::No(Why::NotOnEngine), |s| s.risk.read_only_calls())
    }

    /// Whether the environment's read-only extensions apply to the profile before a server
    /// answered ([`RiskRules::read_only_extensions`]); not on a name no engine serves.
    pub fn read_only_extensions(&self) -> Support {
        self.spec().map_or(Fact::No(Why::NotOnEngine), |s| s.risk.read_only_extensions())
    }

    /// The database whose session presets apply (`None`: no preset is for it).
    pub fn preset(&self) -> Option<Dbms> {
        self.spec().and_then(|s| Dbms::parse(s.preset_key))
    }

    /// The language a session of the profile starts in before it says its mode: the engine
    /// its name names, of a family too; PostgreSQL's ([`Language::default`]) on a name no engine
    /// serves.
    pub fn language(&self) -> Language {
        self.spec().map_or_else(Language::default, |s| s.language)
    }

    /// How the namespaces of the profile's server nest: the named engine's (`None`: no engine
    /// serves the name).
    pub fn hierarchy(&self) -> Option<Hierarchy> {
        self.spec().map(|s| s.hierarchy)
    }

    /// The engine-only fields of the profile form ([`LEGACY_FORM_FIELDS`] on a name no engine
    /// serves).
    pub fn form_fields(&self) -> FormFields {
        self.spec().map_or(LEGACY_FORM_FIELDS, |s| s.form)
    }

    /// The driver row of the profile form and its icon (`None`: no engine serves the name).
    pub fn form_key(&self) -> Option<&'static str> {
        self.spec().map(|s| s.form_key)
    }
}

#[cfg(test)]
mod tests;
