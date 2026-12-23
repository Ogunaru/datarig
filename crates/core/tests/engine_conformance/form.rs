//! What each engine fixes before a session answered: the language a session starts in before it
//! says its mode (`EngineSpec::language`) and the engine-only fields of the profile form
//! (`EngineSpec::form`). No answer depends on the server's version.

use crate::Case;
use crate::Engine::{self, MariaDb, MongoDb, MySql, Pg, Sqlite};

/// `EngineSpec::language` of engine `e`.
pub fn language(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().language)
}

/// `EngineSpec::form` of engine `e`.
pub fn form(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().form)
}

pub fn language_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "a session's language before it says its mode",
        input: (),
        expect: &[
            (Pg, "Sql(Postgres)"),
            (
                MySql,
                "Sql(MySql(MySqlMode { ansi_quotes: false, no_backslash_escapes: false, dollar_quotes: NotRead, ignore_space: false, foreign_charset: false }))",
            ),
            (
                MariaDb,
                "Sql(MariaDb(MySqlMode { ansi_quotes: false, no_backslash_escapes: false, dollar_quotes: NotRead, ignore_space: false, foreign_charset: false }))",
            ),
            (Sqlite, "Sql(Sqlite)"),
            (Engine::SqlServer, "Sql(Mssql)"),
            (MongoDb, "Mongo"),
        ],
    }]
}

pub fn form_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "the profile form's engine-only fields",
        input: (),
        expect: &[
            (Pg, "FormFields { statement_cache: true, server_key: false, startup_sql: true, mongo_uri: false }"),
            (MySql, "FormFields { statement_cache: false, server_key: true, startup_sql: true, mongo_uri: false }"),
            (MariaDb, "FormFields { statement_cache: false, server_key: true, startup_sql: true, mongo_uri: false }"),
            (Sqlite, "FormFields { statement_cache: false, server_key: false, startup_sql: true, mongo_uri: false }"),
            (Engine::SqlServer, "FormFields { statement_cache: false, server_key: false, startup_sql: true, mongo_uri: false }"),
            (MongoDb, "FormFields { statement_cache: false, server_key: false, startup_sql: false, mongo_uri: true }"),
        ],
    }]
}
