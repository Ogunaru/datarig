//! The settings of an engine's session presets the app reads (`SessionRules::settings`): which
//! names set the server's idle limit and the lock wait limits, and how values read. No answer
//! depends on the server's version.

use crate::Case;
use crate::Engine::{self, MariaDb, MongoDb, MySql, Pg, Sqlite};

/// A question of the preset settings.
pub enum Asked {
    /// The names that set the server's idle limit.
    Idle,
    /// The names that set a lock wait limit, with their slots.
    LockWaits,
    /// What a value reads as.
    Wait(&'static str),
}

/// The answer of engine `e`'s preset settings to `q`.
pub fn answer(e: Engine, q: &Asked) -> String {
    let s = e.engine().spec().session.settings();
    match q {
        Asked::Idle => format!("{:?}", s.idle),
        Asked::LockWaits => format!("{:?}", s.lock_waits),
        Asked::Wait(v) => format!("{:?}", (s.wait)(v)),
    }
}

const PG_WAITS: &str = "[(\"lock_timeout\", 0..2)]";
const MY_WAITS: &str = "[(\"lock_wait_timeout\", 0..1), (\"innodb_lock_wait_timeout\", 1..2)]";

pub fn cases() -> Vec<Case<Asked>> {
    vec![
        Case {
            name: "the idle limit's names",
            input: Asked::Idle,
            expect: &[
                (Pg, "[\"idle_session_timeout\"]"),
                (MySql, "[\"wait_timeout\"]"),
                (MariaDb, "[\"wait_timeout\"]"),
                (Sqlite, "[]"),
                (Engine::SqlServer, "[]"),
                (MongoDb, "[]"),
            ],
        },
        Case {
            name: "the lock wait limits' names",
            input: Asked::LockWaits,
            expect: &[
                (Pg, PG_WAITS),
                (MySql, MY_WAITS),
                (MariaDb, MY_WAITS),
                (Sqlite, "[]"),
                (Engine::SqlServer, "[(\"lock_timeout\", 0..2)]"),
                (MongoDb, "[]"),
            ],
        },
        Case {
            name: "0",
            input: Asked::Wait("0"),
            expect: &[
                (Pg, "NoLimit"),
                (MySql, "Unknown"),
                (MariaDb, "Unknown"),
                (Sqlite, "Unknown"),
                (Engine::SqlServer, "Limit(0ns)"),
                (MongoDb, "Unknown"),
            ],
        },
        Case {
            name: "3",
            input: Asked::Wait("3"),
            expect: &[
                (Pg, "Limit(3ms)"),
                (MySql, "Limit(3s)"),
                (MariaDb, "Limit(3s)"),
                (Sqlite, "Unknown"),
                (Engine::SqlServer, "Limit(3ms)"),
                (MongoDb, "Unknown"),
            ],
        },
        Case {
            name: "'3s'",
            input: Asked::Wait("'3s'"),
            expect: &[
                (Pg, "Limit(3s)"),
                (MySql, "Unknown"),
                (MariaDb, "Unknown"),
                (Sqlite, "Unknown"),
                (Engine::SqlServer, "Unknown"),
                (MongoDb, "Unknown"),
            ],
        },
        Case {
            name: "'1.5s'",
            input: Asked::Wait("'1.5s'"),
            expect: &[
                (Pg, "Unknown"),
                (MySql, "Unknown"),
                (MariaDb, "Unknown"),
                (Sqlite, "Unknown"),
                (Engine::SqlServer, "Unknown"),
                (MongoDb, "Unknown"),
            ],
        },
        Case {
            name: "31536001",
            input: Asked::Wait("31536001"),
            expect: &[
                (Pg, "Limit(31536.001s)"),
                (MySql, "Unknown"),
                (MariaDb, "Unknown"),
                (Sqlite, "Unknown"),
                (Engine::SqlServer, "Limit(31536.001s)"),
                (MongoDb, "Unknown"),
            ],
        },
    ]
}
