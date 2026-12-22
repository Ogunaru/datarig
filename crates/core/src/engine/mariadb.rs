//! MariaDB's row of the registry. Its profiles use MySQL's URL form and session presets, and
//! a form row and icon of their own.

use super::mysql::{RDS_MYSQL, family_ask};
use super::mysql_family::{
    DEFAULT_MODE, FAMILY_FORM, FamilyCancel, FamilyCatalogue, FamilyDdl, FamilyExport, FamilyFilter, FamilySession,
    FamilySort, FamilyText, FamilyTx, FamilyValues, family_classifier, family_duplicates_choice, family_filter_calls,
    family_keeps_pending, family_read_only_calls, family_read_only_extensions, family_stored_call_hint,
};
use super::{
    ApplierName, ChannelWords, Charts, LagBytes, LastMessage, ReceiverName, ReplicaWho, ReplicationTerms, RoleWords,
    RoutinesShownTo, SessionIdName, VersionLine, WaitsAsked,
};
use super::{
    EditRules, EngineFacts, EngineId, EngineSpec, Fact, FilterCalls, MYSQL_FAMILY, MonitorRules, MonitorTerms,
    PlanRules, RiskRules, Routes, ServerFacts, Support, Transport, Why,
};
use crate::driver::{EditFormat, ExplainFormat, Hierarchy};
use crate::monitor::action::{
    ActionKind, ActionRoute, ActionTarget, Ask, Denied, Guidance, MYSQL_EXECUTE_DENIED, MYSQL_KILL_DENIED,
    MYSQL_NEEDS_PRIVILEGE, NativeError, Via, Warning,
};
use crate::monitor::{Flavour, MonitorFormat, SessionRow};
use crate::profile::dsn::Scheme;
use crate::sql::dialect::{Dialect, Language};
use crate::sql::risk::Classifier;
use crate::sql::risk::mysql::{Judged, MARIADB_NEWER_THAN_OLDEST};

pub static SPEC: EngineSpec = EngineSpec {
    id: EngineId::MariaDb,
    key: "mariadb",
    aliases: &[],
    family: MYSQL_FAMILY,
    url_schemes: &["mariadb"],
    transport: Transport::Network { scheme: Scheme::MySql, ssh: true },
    preset_key: "mysql",
    form_key: "mariadb",
    hierarchy: Hierarchy::SchemaOnly,
    language: Language::Sql(Dialect::MariaDb(DEFAULT_MODE)),
    form: FAMILY_FORM,
    text: &FamilyText,
    risk: &MariadbRisk,
    tx: &FamilyTx,
    session: &FamilySession,
    cancel: &FamilyCancel,
    values: &FamilyValues { offsets_since: None },
    export: Fact::Known(&FamilyExport),
    edit: Fact::Known(&MariadbEdits),
    catalogue: &FamilyCatalogue,
    ddl: Fact::Known(&FamilyDdl { routines_shown_to: RoutinesShownTo::ShowCreateRoutine }),
    sort: &FamilySort,
    filter: Fact::Known(&FamilyFilter),
    plan: Fact::Known(&MariadbPlan),
    monitor: Fact::Known(&MariadbMonitorRules),
};

/// How MariaDB's statements are judged: the family's classifier of the text's dialect
/// ([`family_classifier`]), which reads a MariaDB session's text with its engine's lists.
struct MariadbRisk;

impl RiskRules for MariadbRisk {
    fn new_classifier(&self, lang: Language, j: Judged) -> Classifier {
        family_classifier(lang.sql_dialect().expect("SQL engine"), j)
    }

    fn read_only_calls(&self) -> Support {
        family_read_only_calls()
    }

    fn read_only_extensions(&self) -> Support {
        family_read_only_extensions()
    }

    /// Never: the family's results are not checked for their text style.
    fn rerun_style(&self, _: &str) -> Option<bool> {
        None
    }

    fn filter_calls(&self) -> FilterCalls {
        family_filter_calls()
    }

    /// Never: no list of the engine's built-ins depends on the server's version.
    fn newer_builtins_unqualified(&self, _: &crate::engine::ServerFacts) -> bool {
        false
    }

    /// Always: MariaDB runs what the comment holds.
    fn refuses_m_bang(&self, _: Judged) -> bool {
        true
    }

    /// On a session judged on its own engine's lists ([`family_stored_call_hint`]), less the
    /// built-ins of MariaDB versions after the oldest.
    fn stored_call_hint(&self, j: Judged, function: &str) -> bool {
        family_stored_call_hint(j, function, MARIADB_NEWER_THAN_OLDEST)
    }
}

/// Which edits MariaDB's servers take.
struct MariadbEdits;

impl EditRules for MariadbEdits {
    /// MariaDB's own form ([`EditFormat::MariaDb`]) on every version of a server whose greeting
    /// names MariaDB, known or not: the form needs nothing a supported version (10.6 on) lacks.
    fn writer(&self, f: &ServerFacts) -> Fact<EditFormat> {
        match &f.detail {
            EngineFacts::MySql(_) | EngineFacts::MariaDb(_) => Fact::Known(EditFormat::MariaDb),
            // Never the facts of a MariaDB greeting.
            EngineFacts::Postgres(_)
            | EngineFacts::Sqlite(_)
            | EngineFacts::SqlServer(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    /// The family's choice ([`family_duplicates_choice`]) with MariaDB's writer.
    fn duplicates_choice(
        &self,
        structure_by: Option<&ServerFacts>,
        applied_by: Option<&ServerFacts>,
        format: EditFormat,
    ) -> Support {
        family_duplicates_choice(|f| self.writer(f), structure_by, applied_by, format)
    }

    /// As MySQL: `SET SESSION sql_notes = 1` and its other forms ([`family_keeps_pending`]).
    fn keeps_pending(&self, lang: Language, sql: &str) -> bool {
        let Some(d) = lang.sql_dialect() else { return false };
        family_keeps_pending(d, sql)
    }
}

/// Which plan format MariaDB's servers give.
struct MariadbPlan;

impl PlanRules for MariadbPlan {
    /// MariaDB's JSON (`EXPLAIN FORMAT=JSON`) on every version of a server whose greeting names
    /// MariaDB, known or not: every supported version has it.
    fn format(&self, f: &ServerFacts) -> Fact<ExplainFormat> {
        match &f.detail {
            EngineFacts::MySql(_) | EngineFacts::MariaDb(_) => Fact::Known(ExplainFormat::MariaDbJson),
            // Never the facts of a MariaDB greeting.
            EngineFacts::Postgres(_)
            | EngineFacts::Sqlite(_)
            | EngineFacts::SqlServer(_)
            | EngineFacts::MongoDb(_) => Fact::Unknown(Why::EnginesDisagree),
        }
    }

    fn before_facts(&self) -> ExplainFormat {
        ExplainFormat::MariaDbJson
    }
}

/// MariaDB's monitor rules (its registry row's).
pub static MARIADB_MONITOR: &dyn MonitorRules = &MariadbMonitorRules;

/// What a monitor may do to the other sessions of MariaDB's servers: nothing yet.
struct MariadbMonitorRules;

/// What the monitor's views call things on MariaDB's servers: as on MySQL's, whose session and
/// lock reads it shares (connections by id, the role by `read_only`, the version with its
/// product's name, starts in whole seconds, every lock wait asked).
const MARIADB_TERMS: MonitorTerms = MonitorTerms {
    session_id: SessionIdName::Id,
    role: RoleWords::ReadOnlyFlag,
    version_line: VersionLine::NumberThenProduct,
    waits_asked: WaitsAsked::All,
    charts: Charts::StatementsAndCommands,
    start_in_seconds: true,
    end_says_rollback: false,
    replication: ReplicationTerms {
        channels: ChannelWords::Named,
        receiver: ReceiverName::Receiver,
        last_message: LastMessage::Heartbeat,
        receiver_line_always: true,
        applier: ApplierName::Applier,
        applied_on_applier_line: true,
        zero_lag_note: true,
        lag_bytes: LagBytes::Fetched,
        replica: ReplicaWho::ClientUserState,
    },
};

/// MariaDB's action routes: `KILL`, which needs `CONNECTION ADMIN` (or `SUPER`) for other
/// accounts' sessions, and on Amazon RDS, which refuses it there, its procedures (MySQL's).
static MARIADB_ROUTES: Routes = Routes {
    standard: ActionRoute { flavour: Flavour::Standard, fallback: None, guidance: MARIADB_STANDARD },
    providers: &[ActionRoute {
        flavour: Flavour::AmazonRds,
        fallback: Some(RDS_MYSQL),
        guidance: Guidance { grants: MARIADB_STANDARD.grants, service_users: &["rdsadmin"] },
    }],
};

const MARIADB_STANDARD: Guidance = Guidance { grants: &["CONNECTION ADMIN"], service_users: &[] };

/// As on MySQL, whose session reads and statements MariaDB's monitor shares: an action is sent
/// only on a connection confirmed direct when it opened (its marker, which needs the performance
/// schema on), to a session told apart by its thread, after a read right before it.
impl MonitorRules for MariadbMonitorRules {
    fn reads(&self, f: &MonitorFormat) -> bool {
        match f {
            MonitorFormat::MariaDb(_) => true,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => false,
        }
    }

    /// Always on its own servers.
    fn acts(&self, f: &MonitorFormat) -> Result<(), Why> {
        match f {
            MonitorFormat::MariaDb(_) => Ok(()),
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => Err(Why::EnginesDisagree),
        }
    }

    /// When the connection's marker was not found on its own id when it opened.
    fn unconfirmed(&self, f: &MonitorFormat) -> bool {
        match f {
            MonitorFormat::MariaDb(m) => m.unconfirmed,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => true,
        }
    }

    /// `@@performance_schema` off (MariaDB's default), as the probe read it.
    fn performance_schema_off(&self, f: &MonitorFormat) -> bool {
        match f {
            MonitorFormat::MariaDb(m) => !m.performance_schema,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => false,
        }
    }

    /// With its performance schema off (where the connection's marker cannot be read), by the
    /// statement's query id (`KILL QUERY ID`); the driver still checks the connection's own id
    /// is the handshake's.
    fn cancels_by_query(&self, f: &MonitorFormat) -> bool {
        match f {
            MonitorFormat::MariaDb(m) => !m.performance_schema,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => false,
        }
    }

    /// Always: the id, with the thread where it is read (the driver refuses a target with
    /// neither its start nor its thread).
    fn identifies(&self, f: &MonitorFormat, _: &SessionRow) -> bool {
        match f {
            MonitorFormat::MariaDb(_) => true,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => false,
        }
    }

    /// No: an unconfirmed connection sends nothing at all ([`MonitorRules::unconfirmed`]).
    fn end_needs_start(&self) -> bool {
        false
    }

    /// Never: a connection not confirmed direct is [`MonitorRules::unconfirmed`].
    fn pooled(&self, f: &MonitorFormat) -> bool {
        match f {
            MonitorFormat::MariaDb(_) => false,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => true,
        }
    }

    /// As on MySQL ([`family_ask`]).
    fn ask(&self, f: &MonitorFormat, row: &SessionRow, kind: ActionKind) -> Ask {
        match f {
            MonitorFormat::MariaDb(_) => family_ask(row, kind),
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => Ask::Modal {
                warnings: vec![
                    Warning::WeakIdentity,
                    Warning::MySqlMaintenance,
                    Warning::MySqlMayLeaveHalfDone,
                    Warning::MySqlTerminateKeepsNonTx,
                ],
            },
        }
    }

    fn routes(&self) -> &'static Routes {
        &MARIADB_ROUTES
    }

    /// The provider's own session; the grant that allows `KILL` (MariaDB refuses another
    /// account's session, and a more privileged one, with the same code); the provider's
    /// procedure the account may not call.
    fn denied(&self, f: &MonitorFormat, target: &ActionTarget, via: Via, e: NativeError) -> Option<Denied> {
        let m = match f {
            MonitorFormat::MariaDb(m) => m,
            MonitorFormat::Postgres(_) | MonitorFormat::MySql(_) => return None,
        };
        let errno = match e {
            NativeError::MySql { errno } => errno,
            NativeError::Pg { .. } => return None,
        };
        let guidance = self.routes().of(m.flavour).guidance;
        let service = target.user.as_deref().is_some_and(|u| guidance.service_users.contains(&u));
        match errno {
            MYSQL_KILL_DENIED | MYSQL_NEEDS_PRIVILEGE if service => Some(Denied::ServiceSession),
            MYSQL_KILL_DENIED | MYSQL_NEEDS_PRIVILEGE => Some(Denied::Grant(guidance.grants)),
            MYSQL_EXECUTE_DENIED => match via {
                Via::Procedure(name) => Some(Denied::ProcedureDenied(name)),
                Via::Standard => None,
            },
            _ => None,
        }
    }

    fn terms(&self) -> &'static MonitorTerms {
        &MARIADB_TERMS
    }
}
