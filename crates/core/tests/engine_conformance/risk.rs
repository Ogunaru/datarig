//! The risk classifier of each engine: class, danger and the read-only verdict of the same
//! statements.

use crate::Engine::{MariaDb, MySql, MySqlDollarNotKnown, MySqlNoBackslashEscapes, Pg, Sqlite};
use crate::{Case, Engine, verdict};
use datarig_core::sql::dialect::Language;
use datarig_core::sql::risk::{Classifier, ReadOnlyContext};

/// The class, the danger and the read-only verdict of `sql` on a session of `e` that prepared
/// nothing.
pub fn classify(e: Engine, sql: &&'static str) -> String {
    classify_lang(e.language(), sql)
}

/// [`classify`] on a session of language `lang`.
pub fn classify_lang(lang: Language, sql: &str) -> String {
    let classifier = Classifier::new(lang);
    let risk = Classifier::classify_once(lang, sql);
    let read_only = classifier.read_only_in(&risk, &ReadOnlyContext::default());
    format!("{:?} {:?} read-only {}", risk.class, risk.danger, verdict(&read_only))
}

const MONGO_UNPARSED: &str = "Unknown Some(Unparsed) read-only Unparsed";

pub fn classifier_cases() -> Vec<Case<&'static str>> {
    vec![
        Case {
            name: "a write after a dollar quote",
            input: "SELECT $$ ' $$; DROP TABLE t; -- '",
            expect: &[
                (Pg, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MySql, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MariaDb, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MySqlDollarNotKnown, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Sqlite, "Read None read-only ok"),
                (Engine::SqlServer, "Unknown Some(Unparsed) read-only Unparsed"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "plain select",
            input: "SELECT 1",
            expect: &[
                (Pg, "Read None read-only ok"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only ok"),
                (Sqlite, "Read None read-only ok"),
                (Engine::SqlServer, "Read None read-only ok"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "bin_to_uuid",
            input: "SELECT BIN_TO_UUID(a) FROM t",
            expect: &[
                (Pg, "Read None read-only UnknownFunction(\"bin_to_uuid\")"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only UnknownFunction(\"BIN_TO_UUID\")"),
                (Sqlite, "Read None read-only UnknownFunction(\"BIN_TO_UUID\")"),
                (Engine::SqlServer, "Read None read-only UnknownFunction(\"BIN_TO_UUID\")"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "any_value",
            input: "SELECT ANY_VALUE(a) FROM t GROUP BY b",
            expect: &[
                (Pg, "Read None read-only ok"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only UnknownFunction(\"ANY_VALUE\")"),
                (Sqlite, "Read None read-only UnknownFunction(\"ANY_VALUE\")"),
                (Engine::SqlServer, "Read None read-only UnknownFunction(\"ANY_VALUE\")"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "analyze table",
            input: "ANALYZE TABLE t",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Maintenance None read-only Class(Maintenance)"),
                (MariaDb, "Maintenance None read-only Class(Maintenance)"),
                (Sqlite, "Maintenance None read-only Class(Maintenance)"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "analyze select",
            input: "ANALYZE SELECT * FROM t",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only ok"),
                (Sqlite, "Maintenance None read-only Class(Maintenance)"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "analyze update",
            input: "ANALYZE FORMAT=JSON UPDATE t SET a = 1 WHERE id = 1",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Write None read-only Class(Write)"),
                (MariaDb, "Write None read-only Class(Write)"),
                (Sqlite, "Maintenance None read-only Class(Maintenance)"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "analyze bare",
            input: "ANALYZE t",
            expect: &[
                (Pg, "Maintenance None read-only Class(Maintenance)"),
                (MySql, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (MariaDb, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Sqlite, "Maintenance None read-only Class(Maintenance)"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "update every row",
            input: "UPDATE t SET a = 1",
            expect: &[
                (Pg, "Write Some(UpdateAll) read-only Class(Write)"),
                (MySql, "Write Some(UpdateAll) read-only Class(Write)"),
                (MariaDb, "Write Some(UpdateAll) read-only Class(Write)"),
                (Sqlite, "Write Some(UpdateAll) read-only Class(Write)"),
                (Engine::SqlServer, "Write Some(UpdateAll) read-only Class(Write)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "delete one row",
            input: "DELETE FROM t WHERE id = 1",
            expect: &[
                (Pg, "Write None read-only Class(Write)"),
                (MySql, "Write None read-only Class(Write)"),
                (MariaDb, "Write None read-only Class(Write)"),
                (Sqlite, "Write None read-only Class(Write)"),
                (Engine::SqlServer, "Write None read-only Class(Write)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "drop table",
            input: "DROP TABLE t",
            expect: &[
                (Pg, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MySql, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MariaDb, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Sqlite, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Engine::SqlServer, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "truncate",
            input: "TRUNCATE t",
            expect: &[
                (Pg, "Ddl Some(Truncate) read-only Class(Ddl)"),
                (MySql, "Ddl Some(Truncate) read-only Class(Ddl)"),
                (MariaDb, "Ddl Some(Truncate) read-only Class(Ddl)"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Ddl Some(Truncate) read-only Class(Ddl)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "create table",
            input: "CREATE TABLE t (a int)",
            expect: &[
                (Pg, "Ddl None read-only Class(Ddl)"),
                (MySql, "Ddl None read-only Class(Ddl)"),
                (MariaDb, "Ddl None read-only Class(Ddl)"),
                (Sqlite, "Ddl None read-only Class(Ddl)"),
                (Engine::SqlServer, "Ddl None read-only Class(Ddl)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "select for update",
            input: "SELECT * FROM t FOR UPDATE",
            expect: &[
                (Pg, "Write None read-only Class(Write)"),
                (MySql, "Write None read-only Class(Write)"),
                (MariaDb, "Write None read-only Class(Write)"),
                (Sqlite, "Read None read-only ok"),
                (Engine::SqlServer, "Write None read-only Class(Write)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "lock tables",
            input: "LOCK TABLES t READ",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Write Some(Locks) read-only Locks"),
                (MariaDb, "Write Some(Locks) read-only Locks"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "executable comment",
            input: "SELECT 1 /*!50000 , 2 */",
            expect: &[
                (Pg, "Read None read-only ok"),
                (MySql, "Unknown Some(ExecutableComment) read-only ExecutableComment"),
                (MariaDb, "Unknown Some(ExecutableComment) read-only ExecutableComment"),
                (Sqlite, "Read None read-only ok"),
                (Engine::SqlServer, "Read None read-only ok"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "mariadb executable comment",
            input: "SELECT 1 /*M!100000 , 2 */",
            expect: &[
                (Pg, "Read None read-only ok"),
                (MySql, "Unknown Some(ExecutableComment) read-only ExecutableComment"),
                (MariaDb, "Unknown Some(ExecutableComment) read-only ExecutableComment"),
                (Sqlite, "Read None read-only ok"),
                (Engine::SqlServer, "Read None read-only ok"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "set sql_mode",
            input: "SET sql_mode = 'ANSI_QUOTES'",
            expect: &[
                (Pg, "Session None read-only Setting"),
                (MySql, "Session Some(Setting) read-only Setting"),
                (MariaDb, "Session Some(Setting) read-only Setting"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "begin",
            input: "BEGIN",
            expect: &[
                (Pg, "Tx None read-only ok"),
                (MySql, "Tx None read-only ok"),
                (MariaDb, "Tx None read-only ok"),
                (Sqlite, "Tx None read-only FileLock"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "explain analyze",
            input: "EXPLAIN ANALYZE SELECT * FROM t",
            expect: &[
                (Pg, "Read None read-only ok"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only ok"),
                (Sqlite, "Maintenance None read-only Class(Maintenance)"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "sleep",
            input: "SELECT SLEEP(1)",
            expect: &[
                (Pg, "Read None read-only UnknownFunction(\"sleep\")"),
                (MySql, "Read None read-only ok"),
                (MariaDb, "Read None read-only ok"),
                (Sqlite, "Read None read-only UnknownFunction(\"SLEEP\")"),
                (Engine::SqlServer, "Read None read-only UnknownFunction(\"SLEEP\")"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "pg_read_file",
            input: "SELECT pg_read_file('/etc/hostname')",
            expect: &[
                (Pg, "Read Some(ServerFile) read-only ServerFile"),
                (MySql, "Read None read-only UnknownFunction(\"pg_read_file\")"),
                (MariaDb, "Read None read-only UnknownFunction(\"pg_read_file\")"),
                (Sqlite, "Read None read-only UnknownFunction(\"pg_read_file\")"),
                (Engine::SqlServer, "Read None read-only UnknownFunction(\"pg_read_file\")"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "user function",
            input: "SELECT my_function(1)",
            expect: &[
                (Pg, "Read None read-only UnknownFunction(\"my_function\")"),
                (MySql, "Read None read-only UnknownFunction(\"my_function\")"),
                (MariaDb, "Read None read-only UnknownFunction(\"my_function\")"),
                (Sqlite, "Read None read-only UnknownFunction(\"my_function\")"),
                (Engine::SqlServer, "Read None read-only UnknownFunction(\"my_function\")"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "backslash before a quote",
            input: "SELECT 'a\\'; DROP TABLE t; -- '",
            expect: &[
                (Pg, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MySql, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MariaDb, "Ddl Some(Drop) read-only Class(Ddl)"),
                (MySqlNoBackslashEscapes, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Sqlite, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Engine::SqlServer, "Ddl Some(Drop) read-only Class(Ddl)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "not sql",
            input: "hello there",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (MariaDb, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "insert returning",
            input: "INSERT INTO t VALUES (1) RETURNING id",
            expect: &[
                (Pg, "Write None read-only Class(Write)"),
                (MySql, "Write None read-only Class(Write)"),
                (MariaDb, "Write None read-only Class(Write)"),
                (Sqlite, "Write None read-only Class(Write)"),
                (Engine::SqlServer, "Write None read-only Class(Write)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "sql server's plan of a write",
            input: "SET SHOWPLAN_XML ON\nGO\nDELETE FROM t\nGO\nSET SHOWPLAN_XML OFF",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (MariaDb, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Read None read-only ok"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
        Case {
            name: "sql server's measured plan of a write",
            input: "SET STATISTICS XML ON\nGO\nDELETE FROM t\nGO\nSET STATISTICS XML OFF",
            expect: &[
                (Pg, "Unknown Some(Unparsed) read-only Unparsed"),
                (MySql, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (MariaDb, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Sqlite, "Unknown Some(Unrecognized) read-only Unrecognized"),
                (Engine::SqlServer, "Write Some(DeleteAll) read-only Class(Write)"),
                (Engine::MongoDb, MONGO_UNPARSED),
            ],
        },
    ]
}
