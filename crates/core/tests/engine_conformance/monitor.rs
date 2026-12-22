//! How each engine's monitor sends an action on every provider (`monitor::action::route`): the
//! provider's procedures that stop a session when the standard statement is refused, the codes
//! that call for them, and the grants and service accounts a refusal names; and what the
//! monitor's views call things on each engine (`MonitorRules::terms`); and where MySQL's row lock
//! waits are read (`format::confirms_server`, `MySqlMonitor::lock_waits`); and whether an action
//! may be asked at all (`action::rules_for`). MariaDB's terms are MySQL's, whose reads it
//! shares; its route is `KILL`, and Amazon RDS's procedures where RDS refuses it.

use crate::Case;
use crate::Engine::{self, MariaDb, MySql, Pg, Sqlite};
use datarig_core::engine::{
    EngineFacts, EngineId, Fact, MARIADB_MONITOR, MonitorTerms, MyFacts, ReplicationTerms, ServerFacts, Topology,
    Version, Why,
};
use datarig_core::monitor::action::{route, rules_for, rules_for_with};
use datarig_core::monitor::decode::{self, Answer};
use datarig_core::monitor::format::confirms_server;
use datarig_core::monitor::{
    Flavour, MariaDbMonitor, MonitorFormat, MySqlMonitor, Part, PgMonitor, Readable, Route, Timestamp,
};

/// A PostgreSQL server of `flavour`, as its probe reads it.
fn pg(flavour: Flavour) -> MonitorFormat {
    MonitorFormat::Postgres(PgMonitor {
        version: 170011,
        superuser: false,
        read_all_stats: true,
        signal_backend: false,
        flavour,
        route: Route::Direct,
    })
}

/// A MySQL server of `flavour`, as its probe reads it.
fn mysql(flavour: Flavour) -> MonitorFormat {
    MonitorFormat::MySql(MySqlMonitor {
        version: 80411,
        performance_schema: true,
        user: "zz_admin".into(),
        process: Readable::Yes,
        innodb_trx: Readable::Yes,
        metadata_locks: Readable::Yes,
        statements: Readable::Yes,
        threads: Readable::Yes,
        unconfirmed: false,
        version_confirmed: true,
        flavour,
    })
}

/// A MariaDB server of `flavour`, as its probe reads it.
fn mariadb_format(flavour: Flavour) -> MonitorFormat {
    MonitorFormat::MariaDb(MariaDbMonitor {
        version: 110413,
        performance_schema: false,
        user: "zz_admin".into(),
        process: Readable::Yes,
        innodb_trx: Readable::Yes,
        metadata_locks: Readable::Unknown,
        statements: Readable::Unknown,
        threads: Readable::Yes,
        unconfirmed: false,
        flavour,
    })
}

/// The monitor rules of an engine that has none: why.
fn none(id: EngineId) -> String {
    match &id.spec().monitor {
        Fact::Known(rules) => format!("Known({:?})", rules.routes().standard),
        Fact::No(why) => format!("No({why:?})"),
        Fact::Unknown(why) => format!("Unknown({why:?})"),
    }
}

/// The route of a server of the engine of `flavour`.
pub fn route_of(e: Engine, flavour: &Flavour) -> String {
    let format = match e {
        Pg => pg(*flavour),
        MySql => mysql(*flavour),
        MariaDb => mariadb_format(*flavour),
        Engine::Sqlite => return none(EngineId::Sqlite),
        Engine::SqlServer => return none(EngineId::SqlServer),
        Engine::MongoDb => return none(EngineId::MongoDb),
        other => panic!("{other:?} is not a column of the monitor routes table"),
    };
    let r = match route(&format) {
        Ok(r) => r,
        Err(why) => return format!("Err({why:?})"),
    };
    let fallback = match r.fallback {
        Some(f) => format!("{} / {} on {:?}", f.cancel, f.terminate, f.on),
        None => "none".to_string(),
    };
    format!(
        "{:?} | fallback {fallback} | grants {:?} | service {:?}",
        r.flavour, r.guidance.grants, r.guidance.service_users
    )
}

/// What an engine without a monitor answers.
const NO_MONITOR: &str = "No(NotOnEngine)";

pub fn route_cases() -> Vec<Case<Flavour>> {
    vec![
        Case {
            name: "standard",
            input: Flavour::Standard,
            expect: &[
                (Pg, "Standard | fallback none | grants [\"pg_signal_backend\"] | service []"),
                (MySql, "Standard | fallback none | grants [\"CONNECTION_ADMIN\"] | service []"),
                (MariaDb, "Standard | fallback none | grants [\"CONNECTION ADMIN\"] | service []"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "Amazon RDS",
            input: Flavour::AmazonRds,
            expect: &[
                (
                    Pg,
                    "AmazonRds | fallback none | grants [\"rds_superuser\", \"pg_signal_backend\"] | service [\"rdsadmin\"]",
                ),
                (
                    MySql,
                    "AmazonRds | fallback mysql.rds_kill_query / mysql.rds_kill on [1095] | grants [\"CONNECTION_ADMIN\"] | service [\"rdsadmin\"]",
                ),
                (
                    MariaDb,
                    "AmazonRds | fallback mysql.rds_kill_query / mysql.rds_kill on [1095] | grants [\"CONNECTION ADMIN\"] | service [\"rdsadmin\"]",
                ),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "Amazon Aurora",
            input: Flavour::AmazonAurora,
            expect: &[
                (
                    Pg,
                    "AmazonAurora | fallback none | grants [\"rds_superuser\", \"pg_signal_backend\"] | service [\"rdsadmin\"]",
                ),
                (
                    MySql,
                    "AmazonAurora | fallback mysql.rds_kill_query / mysql.rds_kill on [1095] | grants [\"CONNECTION_ADMIN\"] | service [\"rdsadmin\"]",
                ),
                (MariaDb, "Standard | fallback none | grants [\"CONNECTION ADMIN\"] | service []"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "Google Cloud SQL",
            input: Flavour::GoogleCloudSql,
            expect: &[
                (
                    Pg,
                    "GoogleCloudSql | fallback none | grants [\"cloudsqlsuperuser\", \"pg_signal_backend\"] | service [\"cloudsqladmin\"]",
                ),
                // Not listed for MySQL: the standard route.
                (MySql, "Standard | fallback none | grants [\"CONNECTION_ADMIN\"] | service []"),
                (MariaDb, "Standard | fallback none | grants [\"CONNECTION ADMIN\"] | service []"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "Google AlloyDB",
            input: Flavour::GoogleAlloyDb,
            expect: &[
                (
                    Pg,
                    "GoogleAlloyDb | fallback none | grants [\"alloydbsuperuser\", \"pg_signal_backend\"] | service []",
                ),
                (MySql, "Standard | fallback none | grants [\"CONNECTION_ADMIN\"] | service []"),
                (MariaDb, "Standard | fallback none | grants [\"CONNECTION ADMIN\"] | service []"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "Azure Database",
            input: Flavour::AzureDatabase,
            expect: &[
                (
                    Pg,
                    "AzureDatabase | fallback none | grants [\"azure_pg_admin\", \"pg_signal_backend\"] | service [\"azuresu\"]",
                ),
                (
                    MySql,
                    "AzureDatabase | fallback mysql.az_kill_query / mysql.az_kill on [1095] | grants [\"CONNECTION_ADMIN\"] | service [\"azure_superuser\"]",
                ),
                (MariaDb, "Standard | fallback none | grants [\"CONNECTION ADMIN\"] | service []"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
    ]
}

/// Whether an action on another session may be asked on a server of column `e` of `flavour`,
/// as `action::rules_for` answers before any other question of an action: through the
/// registry, then through the engine's own rules (MariaDB's are not in the registry yet).
pub fn acts_of(e: Engine, flavour: &Flavour) -> String {
    let (format, own) = match e {
        Pg | MySql => {
            let format = match e {
                Pg => pg(*flavour),
                _ => mysql(*flavour),
            };
            let Ok(own) = format.rules() else { panic!("{e:?} has monitor rules") };
            (format, own)
        }
        MariaDb => (mariadb_format(*flavour), MARIADB_MONITOR),
        Engine::Sqlite => return none(EngineId::Sqlite),
        Engine::SqlServer => return none(EngineId::SqlServer),
        Engine::MongoDb => return none(EngineId::MongoDb),
        other => panic!("{other:?} is not a column of the monitor actions table"),
    };
    let answer = |r: Result<_, Why>| match r {
        Ok(_) => "Ok".to_string(),
        Err(why) => format!("Err({why:?})"),
    };
    format!("registry {} | own rules {}", answer(rules_for(&format)), answer(rules_for_with(Ok(own), &format)))
}

/// Actions are asked on PostgreSQL, MySQL and MariaDB on every provider.
pub fn acts_cases() -> Vec<Case<Flavour>> {
    let case = |name, input| Case {
        name,
        input,
        expect: &[
            (Pg, "registry Ok | own rules Ok"),
            (MySql, "registry Ok | own rules Ok"),
            (MariaDb, "registry Ok | own rules Ok"),
            (Sqlite, NO_MONITOR),
            (Engine::SqlServer, "No(NotBuilt)"),
            (Engine::MongoDb, "No(NotBuilt)"),
        ],
    };
    vec![
        case("standard", Flavour::Standard),
        case("Amazon RDS", Flavour::AmazonRds),
        case("Amazon Aurora", Flavour::AmazonAurora),
        case("Google Cloud SQL", Flavour::GoogleCloudSql),
        case("Google AlloyDB", Flavour::GoogleAlloyDb),
        case("Azure Database", Flavour::AzureDatabase),
    ]
}

/// Every field of `t`, by name, as its value reads.
pub fn term_fields(t: &MonitorTerms) -> Vec<(&'static str, String)> {
    let MonitorTerms {
        session_id,
        role,
        version_line,
        waits_asked,
        charts,
        start_in_seconds,
        end_says_rollback,
        replication,
    } = *t;
    let ReplicationTerms {
        channels,
        receiver,
        last_message,
        receiver_line_always,
        applier,
        applied_on_applier_line,
        zero_lag_note,
        lag_bytes,
        replica,
    } = replication;
    vec![
        ("session id", format!("{session_id:?}")),
        ("role", format!("{role:?}")),
        ("version line", format!("{version_line:?}")),
        ("waits asked", format!("{waits_asked:?}")),
        ("charts", format!("{charts:?}")),
        ("start in seconds", format!("{start_in_seconds:?}")),
        ("end says rollback", format!("{end_says_rollback:?}")),
        ("replication channels", format!("{channels:?}")),
        ("replication receiver", format!("{receiver:?}")),
        ("replication last message", format!("{last_message:?}")),
        ("replication receiver line always", format!("{receiver_line_always:?}")),
        ("replication applier", format!("{applier:?}")),
        ("replication applied on applier line", format!("{applied_on_applier_line:?}")),
        ("replication zero lag note", format!("{zero_lag_note:?}")),
        ("replication lag bytes", format!("{lag_bytes:?}")),
        ("replication replica", format!("{replica:?}")),
    ]
}

/// Field `field` of the engine's monitor terms, or why the engine has none.
pub fn term_of(e: Engine, field: &&'static str) -> String {
    let id = match e {
        Pg => EngineId::Postgres,
        MySql => EngineId::MySql,
        MariaDb => EngineId::MariaDb,
        Engine::Sqlite => EngineId::Sqlite,
        Engine::SqlServer => EngineId::SqlServer,
        Engine::MongoDb => EngineId::MongoDb,
        other => panic!("{other:?} is not a column of the monitor terms table"),
    };
    let rules = match &id.spec().monitor {
        Fact::Known(rules) => *rules,
        Fact::No(why) => return format!("No({why:?})"),
        Fact::Unknown(why) => return format!("Unknown({why:?})"),
    };
    let fields = term_fields(rules.terms());
    match fields.into_iter().find(|(name, _)| name == field) {
        Some((_, value)) => value,
        None => panic!("{field} is not a field of the monitor terms"),
    }
}

/// Each field of the monitor terms: its value on every engine.
pub fn term_cases() -> Vec<Case<&'static str>> {
    vec![
        Case {
            name: "session id",
            input: "session id",
            expect: &[
                (Pg, "Pid"),
                (MySql, "Id"),
                (MariaDb, "Id"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "role",
            input: "role",
            expect: &[
                (Pg, "Recovery"),
                (MySql, "ReadOnlyFlag"),
                (MariaDb, "ReadOnlyFlag"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "version line",
            input: "version line",
            expect: &[
                (Pg, "UpToBuild"),
                (MySql, "NumberThenProduct"),
                (MariaDb, "NumberThenProduct"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "waits asked",
            input: "waits asked",
            expect: &[
                (Pg, "Longest"),
                (MySql, "All"),
                (MariaDb, "All"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "charts",
            input: "charts",
            expect: &[
                (Pg, "RowsAndStates"),
                (MySql, "StatementsAndCommands"),
                (MariaDb, "StatementsAndCommands"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "start in seconds",
            input: "start in seconds",
            expect: &[
                (Pg, "false"),
                (MySql, "true"),
                (MariaDb, "true"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "end says rollback",
            input: "end says rollback",
            expect: &[
                (Pg, "true"),
                (MySql, "false"),
                (MariaDb, "false"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication channels",
            input: "replication channels",
            expect: &[
                (Pg, "Streams"),
                (MySql, "Named"),
                (MariaDb, "Named"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication receiver",
            input: "replication receiver",
            expect: &[
                (Pg, "WalReceiver"),
                (MySql, "Receiver"),
                (MariaDb, "Receiver"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication last message",
            input: "replication last message",
            expect: &[
                (Pg, "Message"),
                (MySql, "Heartbeat"),
                (MariaDb, "Heartbeat"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication receiver line always",
            input: "replication receiver line always",
            expect: &[
                (Pg, "false"),
                (MySql, "true"),
                (MariaDb, "true"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication applier",
            input: "replication applier",
            expect: &[
                (Pg, "Replay"),
                (MySql, "Applier"),
                (MariaDb, "Applier"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication applied on applier line",
            input: "replication applied on applier line",
            expect: &[
                (Pg, "false"),
                (MySql, "true"),
                (MariaDb, "true"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication zero lag note",
            input: "replication zero lag note",
            expect: &[
                (Pg, "false"),
                (MySql, "true"),
                (MariaDb, "true"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication lag bytes",
            input: "replication lag bytes",
            expect: &[
                (Pg, "Behind"),
                (MySql, "Fetched"),
                (MariaDb, "Fetched"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "replication replica",
            input: "replication replica",
            expect: &[
                (Pg, "NameClientStateSync"),
                (MySql, "ClientUserState"),
                (MariaDb, "ClientUserState"),
                (Sqlite, "No(NotOnEngine)"),
                (Engine::SqlServer, "No(NotBuilt)"),
                (Engine::MongoDb, "No(NotBuilt)"),
            ],
        },
    ]
}

/// The facts of a monitor session of column `e` on a server whose probe reads `version`: the
/// version known and the session direct where the column's reports agree.
fn lock_wait_facts(e: Engine, version: u32) -> ServerFacts {
    let v = Version::new((version / 10000) as u16, (version / 100 % 100) as u16, (version % 100) as u16);
    let direct = Fact::Known(Topology::Direct);
    let (version, topology, greeting) = match e {
        MySql => (Fact::Known(v), direct, EngineId::MySql),
        Engine::MySqlVersionUnknown => (Fact::Unknown(Why::VersionUnknown), direct, EngineId::MySql),
        Engine::MySqlVersionsDisagree => (Fact::Unknown(Why::VersionsDisagree), direct, EngineId::MySql),
        Engine::MySqlEnginesDisagree => {
            (Fact::Unknown(Why::EnginesDisagree), Fact::Unknown(Why::EnginesDisagree), EngineId::MariaDb)
        }
        Engine::MySqlNotChecked => (Fact::Known(v), Fact::Unknown(Why::NotChecked), EngineId::MySql),
        other => panic!("{other:?} is not a MySQL column of the row lock waits table"),
    };
    ServerFacts {
        version,
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology,
        detail: EngineFacts::MySql(MyFacts::new(v, greeting)),
    }
}

/// Whether a monitor session of column `e` whose probe reads `version` reads the row lock
/// waits, or why not: on MySQL as the driver sets it up (`format::confirms_server`) and the
/// decoder says it. PostgreSQL's lock read has no such gate; MariaDB's
/// (`information_schema.INNODB_LOCK_WAITS`) none of version or connection either, only `PROCESS`.
pub fn row_lock_waits(e: Engine, version: &u32) -> String {
    match e {
        Pg | Engine::PgVersionUnknown => return "pg_locks, no gate".to_string(),
        MariaDb | Engine::MariaDbVersionUnknown | Engine::MariaDbVersionsDisagree => {
            let MonitorFormat::MariaDb(m) = mariadb_format(Flavour::Standard) else { unreachable!("a MariaDB format") };
            return match datarig_core::monitor::decode::mariadb::row_waits(&m) {
                None => MARIADB_LOCKS.to_string(),
                Some(need) => format!("not read: {need:?}"),
            };
        }
        Engine::Sqlite | Engine::SqliteVersionUnknown => return none(EngineId::Sqlite),
        Engine::SqlServer | Engine::SqlServerVersionUnknown => return none(EngineId::SqlServer),
        Engine::MongoDb | Engine::MongoDbVersionUnknown => return none(EngineId::MongoDb),
        _ => {}
    }
    let MonitorFormat::MySql(base) = mysql(Flavour::Standard) else { unreachable!("a MySQL format") };
    let confirmed = confirms_server(&lock_wait_facts(e, *version), *version);
    let my = MySqlMonitor { version: *version, version_confirmed: confirmed, ..base };
    let answers: Vec<Answer> = (0..usize::from(my.lock_waits()) + 1).map(|_| Answer::Rows(Vec::new())).collect();
    match decode::mysql::locks(&answers, &my, Timestamp(1)) {
        Ok((_, hidden)) => match hidden.iter().find(|h| h.part == Part::RowLockWaits) {
            Some(h) => format!("not read: {:?}", h.need),
            None => "read".to_string(),
        },
        Err(e) => format!("Err({e:?})"),
    }
}

const TOO_OLD: &str = "not read: Version(\"MySQL 8.0.38 or later in 8.0, or 8.4 or later\")";
const UNCONFIRMED: &str = "not read: Unconfirmed";
const PG_LOCKS: &str = "pg_locks, no gate";
const MARIADB_LOCKS: &str = "INNODB_LOCK_WAITS, no gate but PROCESS";

/// The probe's version on every session shape: read only where the fix is in and the facts
/// confirm the server; the version is said first.
pub fn row_lock_wait_cases() -> Vec<Case<u32>> {
    let case = |name, input, mysql| Case {
        name,
        input,
        expect: Vec::leak(vec![
            (Pg, PG_LOCKS),
            (Engine::PgVersionUnknown, PG_LOCKS),
            (MySql, mysql),
            (Engine::MySqlVersionUnknown, if mysql == "read" { UNCONFIRMED } else { mysql }),
            (Engine::MySqlVersionsDisagree, if mysql == "read" { UNCONFIRMED } else { mysql }),
            (Engine::MySqlEnginesDisagree, if mysql == "read" { UNCONFIRMED } else { mysql }),
            (Engine::MySqlNotChecked, if mysql == "read" { UNCONFIRMED } else { mysql }),
            (MariaDb, MARIADB_LOCKS),
            (Engine::MariaDbVersionUnknown, MARIADB_LOCKS),
            (Engine::MariaDbVersionsDisagree, MARIADB_LOCKS),
            (Engine::Sqlite, NO_MONITOR),
            (Engine::SqliteVersionUnknown, NO_MONITOR),
            (Engine::SqlServer, "No(NotBuilt)"),
            (Engine::SqlServerVersionUnknown, "No(NotBuilt)"),
            (Engine::MongoDb, "No(NotBuilt)"),
            (Engine::MongoDbVersionUnknown, "No(NotBuilt)"),
        ]),
    };
    vec![
        case("8.0.37", 80037, TOO_OLD),
        case("8.0.38", 80038, "read"),
        case("8.3.0", 80300, TOO_OLD),
        case("8.4.0", 80400, "read"),
        case("8.4.11", 80411, "read"),
    ]
}
