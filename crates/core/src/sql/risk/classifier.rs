//! The risk classifier of a language: what the app asks about a statement, whatever the
//! dialect. PostgreSQL's is the parse-tree classifier of this module ([`Prepared`],
//! [`repeat`]); MySQL's reads the text's tokens ([`mysql`]), and so do SQLite's ([`sqlite`])
//! and SQL Server's ([`mssql`]). Each call forwards to one of them unchanged.

use super::mysql::{self, Judge, Judged};
use super::repeat::{self, NotRepeatable};
use super::{Form, Prepared, ReadOnlyBlock, ReadOnlyContext, Risk, TxStep};
use super::{mssql, sqlite};
use crate::engine::EngineId;
use crate::sql::dialect::{Dialect, Language, MySqlMode};

/// The classifier of one session's statements, with what the session prepared so far (see
/// [`Prepared`]). Built for a language ([`Classifier::new`]); a tab whose language changes
/// gets a new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Classifier {
    /// PostgreSQL, with the session's prepared statements.
    Pg(Prepared),
    /// MySQL, read in the session's sql mode, its calls judged on the engines `Judged` says
    /// ([`Judge`]). Prepared statements are not remembered: every `EXECUTE` is one of an
    /// unknown statement.
    MySql(MySqlMode, Judged),
    /// MariaDB, read as MySQL's classifier reads MySQL, its calls judged on the engines `Judged`
    /// says: MariaDB's own lists ([`mysql::MARIADB_TABLES`]), and MySQL's too when the server's
    /// reports name both engines. Prepared statements are not remembered.
    MariaDb(MySqlMode, Judged),
    /// SQLite, read as the library reads it. Prepared statements are not remembered: the
    /// library has no `PREPARE`.
    Sqlite,
    /// SQL Server, read as a session with the options the app sets at connect reads it.
    /// Prepared statements are not remembered: `sp_prepare` is a procedure, whose calls are
    /// judged as any procedure's.
    Mssql,
    /// MongoDB JSON command documents ([`crate::mongo::risk`]).
    Mongo,
}

impl Default for Classifier {
    /// The classifier of the default language, with nothing prepared.
    fn default() -> Self {
        Self::new(Language::default())
    }
}

impl Classifier {
    /// The classifier of `lang` for a session that prepared nothing.
    pub fn new(lang: Language) -> Self {
        match lang {
            Language::Sql(Dialect::Postgres) => Self::Pg(Prepared::default()),
            Language::Sql(Dialect::MySql(mode)) => Self::MySql(mode, Judged::Own),
            Language::Sql(Dialect::MariaDb(mode)) => Self::MariaDb(mode, Judged::Own),
            Language::Sql(Dialect::Sqlite) => Self::Sqlite,
            Language::Sql(Dialect::Mssql) => Self::Mssql,
            Language::Mongo => Self::Mongo,
        }
    }

    /// A classifier of the same language judged on the same engines, with nothing prepared.
    pub fn fresh(&self) -> Self {
        match self {
            Self::Pg(_) => Self::Pg(Prepared::default()),
            Self::MySql(..) | Self::MariaDb(..) | Self::Sqlite | Self::Mssql | Self::Mongo => self.clone(),
        }
    }

    /// The same classifier judging a MySQL-family session's text on the engines `judged` says
    /// (the server's reports); the others unchanged.
    pub fn judged_on(self, judged: Judged) -> Self {
        match self {
            Self::MySql(mode, _) => Self::MySql(mode, judged),
            Self::MariaDb(mode, _) => Self::MariaDb(mode, judged),
            other => other,
        }
    }

    /// [`Classifier::session_set`] for a session whose server has said which engine it is: a
    /// MySQL-family statement judged on that engine's own lists (both where [`Judged`] says so,
    /// [`mysql::session_set_on_server`]); the other engines' as before.
    pub fn session_set_here(&self, sql: &str) -> Result<super::SessionSet, super::SetProblem> {
        match self {
            Self::MySql(_, judged) => mysql::session_set_on_server(sql, false, *judged),
            Self::MariaDb(_, judged) => mysql::session_set_on_server(sql, true, *judged),
            Self::Pg(_) | Self::Sqlite | Self::Mssql | Self::Mongo => Self::session_set(self.language(), sql),
        }
    }

    /// The engines it judges a MySQL-family session's text on; PostgreSQL's, SQLite's, SQL
    /// Server's and MongoDB's always their own.
    pub fn judged(&self) -> Judged {
        match self {
            Self::Pg(_) | Self::Sqlite | Self::Mssql | Self::Mongo => Judged::Own,
            Self::MySql(_, j) | Self::MariaDb(_, j) => *j,
        }
    }

    /// Whether its session refuses text the user wrote holding `/*M!`, as the engine's rules say
    /// ([`crate::engine::RiskRules::refuses_m_bang`]).
    pub fn refuses_m_bang(&self) -> bool {
        self.language().engine().spec().risk.refuses_m_bang(self.judged())
    }

    /// The engine a read-only profile names when it refuses a call of `function` (as written)
    /// as not a built-in, saying the engine's read-only profiles refuse it as a stored or loadable
    /// function, as the engine's rules say ([`crate::engine::RiskRules::stored_call_hint`]);
    /// `None` when it says nothing of it.
    pub fn stored_call_engine(&self, function: &str) -> Option<EngineId> {
        let engine = self.language().engine();
        engine.spec().risk.stored_call_hint(self.judged(), function).then_some(engine)
    }

    /// The language it classifies.
    pub fn language(&self) -> Language {
        match self {
            Self::Pg(_) => Language::Sql(Dialect::Postgres),
            Self::MySql(mode, _) => Language::Sql(Dialect::MySql(*mode)),
            Self::MariaDb(mode, _) => Language::Sql(Dialect::MariaDb(*mode)),
            Self::Sqlite => Language::Sql(Dialect::Sqlite),
            Self::Mssql => Language::Sql(Dialect::Mssql),
            Self::Mongo => Language::Mongo,
        }
    }

    /// The risk of `sql` (one statement or several) on this session, and what it prepares
    /// or deallocates ([`Prepared::classify`]).
    pub fn classify(&mut self, sql: &str) -> Risk {
        match self {
            Self::Pg(p) => p.classify(sql),
            Self::MySql(mode, j) => mysql::classify(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::classify(sql, Judge::mariadb(*mode).judged(*j)),
            Self::Sqlite => sqlite::classify(sql),
            Self::Mssql => mssql::classify(sql),
            Self::Mongo => crate::mongo::risk::classify(sql),
        }
    }

    /// Whether a read-only policy lets `risk`, a statement this classifier judged, run in `cx`
    /// ([`Risk::read_only_in`]), said as its engine says it: on SQLite a statement that asks for
    /// a read-write transaction opens one (`BEGIN`, `SAVEPOINT`), which holds a lock of the
    /// database file until it ends ([`ReadOnlyBlock::FileLock`]).
    pub fn read_only_in(&self, risk: &Risk, cx: &ReadOnlyContext) -> Result<(), ReadOnlyBlock> {
        let verdict = risk.read_only_in(cx);
        match self {
            Self::Pg(_) | Self::MySql(..) | Self::MariaDb(..) | Self::Mssql | Self::Mongo => verdict,
            Self::Sqlite => verdict.map_err(|b| match b {
                ReadOnlyBlock::ReadWrite => ReadOnlyBlock::FileLock,
                b => b,
            }),
        }
    }

    /// The risk of `sql` in `lang` on a session that prepared nothing (a one-off look).
    pub fn classify_once(lang: Language, sql: &str) -> Risk {
        Self::new(lang).classify(sql)
    }

    /// Forget every name `sql` may have prepared, deallocated or discarded, when whether it
    /// succeeded is unknown ([`Prepared::forget`]).
    pub fn forget(&mut self, sql: &str) {
        match self {
            Self::Pg(p) => p.forget(sql),
            Self::MySql(..) | Self::MariaDb(..) | Self::Sqlite | Self::Mssql | Self::Mongo => {}
        }
    }

    /// Whether the session has a statement prepared as `name` ([`Prepared::knows`]).
    pub fn knows(&self, name: &str) -> bool {
        match self {
            Self::Pg(p) => p.knows(name),
            Self::MySql(..) | Self::MariaDb(..) | Self::Sqlite | Self::Mssql | Self::Mongo => false,
        }
    }

    /// Whether the app may run `sql` again or count its rows, as far as its text tells
    /// ([`repeat::repeatable`]).
    pub fn repeatable(&self, sql: &str) -> Result<(), NotRepeatable> {
        match self {
            Self::Pg(_) => repeat::repeatable(sql),
            Self::MySql(mode, j) => mysql::repeatable(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::repeatable(sql, Judge::mariadb(*mode).judged(*j)),
            Self::Sqlite => sqlite::repeatable(sql),
            Self::Mssql => mssql::repeatable(sql),
            Self::Mongo => Err(NotRepeatable::NotSelect),
        }
    }

    /// [`Classifier::repeatable`] without PostgreSQL's rule on `standard_conforming_strings`
    /// ([`repeat::plain_read`]), for [`Classifier::tx_step`].
    fn plain_read(&self, sql: &str) -> Result<(), NotRepeatable> {
        match self {
            Self::Pg(_) => repeat::plain_read(sql),
            Self::MySql(mode, j) => mysql::repeatable(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::repeatable(sql, Judge::mariadb(*mode).judged(*j)),
            Self::Sqlite => sqlite::repeatable(sql),
            Self::Mssql => mssql::repeatable(sql),
            Self::Mongo => Err(NotRepeatable::NotSelect),
        }
    }

    /// Whether `sql` reads the session's time zone ([`mysql::reads_zone`]): run again, its rows
    /// are those of the first run only while the zone is the same. Never on PostgreSQL, nor on
    /// SQLite, SQL Server and MongoDB, which have no session time zone.
    pub fn reads_zone(&self, sql: &str) -> bool {
        match self {
            Self::Pg(_) | Self::Sqlite | Self::Mssql | Self::Mongo => false,
            Self::MySql(mode, j) => mysql::reads_zone(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::reads_zone(sql, Judge::mariadb(*mode).judged(*j)),
        }
    }

    /// Whether the query `sql` sorts its rows at the top ([`repeat::ordered`]).
    pub fn ordered(&self, sql: &str) -> bool {
        match self {
            Self::Pg(_) => repeat::ordered(sql),
            Self::MySql(mode, j) => mysql::ordered(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::ordered(sql, Judge::mariadb(*mode).judged(*j)),
            Self::Sqlite => sqlite::ordered(sql),
            Self::Mssql => mssql::ordered(sql),
            Self::Mongo => false,
        }
    }

    /// Where the statement `sql` runs on a session that commits by hand while no transaction
    /// is open ([`TxStep`], [`super::tx_step`]), with what the session prepared so far (an
    /// `EXECUTE` has its statement's risk; one of a name not known to be prepared opens the
    /// transaction). A read runs outside only when it is one statement that the plain-`SELECT`
    /// allowlist takes, but for its rule on `standard_conforming_strings`
    /// ([`Classifier::repeatable`]; on MySQL also one that only reads a
    /// variable), or a `SHOW`, a `HELP`, a `DESCRIBE` or an `EXPLAIN` without `ANALYZE` that
    /// calls nothing. Several statements, a text that cannot be read and anything unknown open
    /// it.
    ///
    /// Judged on two engines ([`Judged::WithSibling`]), a statement whose step the two give
    /// differently opens the transaction.
    pub fn tx_step(&self, sql: &str) -> TxStep {
        let (form, risk) = match self {
            Self::Pg(p) => (super::form(sql), p.clone().classify(sql)),
            Self::MySql(mode, Judged::WithSibling) | Self::MariaDb(mode, Judged::WithSibling) => {
                let mysql = Self::MySql(*mode, Judged::Own).tx_step(sql);
                let mariadb = Self::MariaDb(*mode, Judged::Own).tx_step(sql);
                return if mysql == mariadb { mysql } else { TxStep::Opens };
            }
            Self::MySql(mode, Judged::Own) => {
                (mysql::form(sql, Judge::mysql(*mode)), mysql::classify(sql, Judge::mysql(*mode)))
            }
            Self::MariaDb(mode, Judged::Own) => {
                (mysql::form(sql, Judge::mariadb(*mode)), mysql::classify(sql, Judge::mariadb(*mode)))
            }
            Self::Sqlite => (sqlite::form(sql), sqlite::classify(sql)),
            Self::Mssql => (mssql::form(sql), mssql::classify(sql)),
            Self::Mongo => return TxStep::Outside,
        };
        let plain_read = match form {
            None => return TxStep::Opens,
            // The allowlist without its rule on standard_conforming_strings: a read runs outside
            // a transaction as it did, and the classifier reads it both ways for what it writes.
            Some(Form::Query) => match self.plain_read(sql) {
                Ok(()) => true,
                // A variable's value may differ on the next run; reading it changes nothing.
                Err(NotRepeatable::Variable(_)) => matches!(self, Self::MySql(..) | Self::MariaDb(..)),
                Err(_) => false,
            },
            Some(Form::Plain) => true,
            Some(Form::Opens | Form::Other) => false,
        };
        super::tx_step(&risk, plain_read, form == Some(Form::Opens))
    }

    /// Whether `sql` in `lang` may be a statement a query session starts with (a session
    /// preset's, a profile's own): one statement that sets the session's settings and nothing
    /// else ([`super::session_set`]). MySQL text is read in the default sql mode and with
    /// `ANSI_QUOTES`, as on MySQL and on MariaDB (the server and its mode are not known before
    /// the session opens): the worse counts.
    pub fn session_set(lang: Language, sql: &str) -> Result<super::SessionSet, super::SetProblem> {
        match lang {
            Language::Sql(Dialect::Postgres) => super::session_set::session_set_pg(sql),
            Language::Sql(Dialect::MySql(_) | Dialect::MariaDb(_)) => mysql::session_set(sql),
            Language::Sql(Dialect::Sqlite) => sqlite::session_set(sql),
            Language::Sql(Dialect::Mssql) => mssql::session_set(sql),
            Language::Mongo => Err(super::SetProblem::NotSet),
        }
    }

    /// The query that counts the rows of `sql` ([`repeat::count_query`]).
    pub fn count_query(&self, sql: &str) -> Result<String, NotRepeatable> {
        match self {
            Self::Pg(_) => repeat::count_query(sql),
            Self::MySql(mode, j) => mysql::count_query(sql, Judge::mysql(*mode).judged(*j)),
            Self::MariaDb(mode, j) => mysql::count_query(sql, Judge::mariadb(*mode).judged(*j)),
            Self::Sqlite => sqlite::count_query(sql),
            Self::Mssql => mssql::count_query(sql),
            Self::Mongo => Err(NotRepeatable::NotSelect),
        }
    }
}

#[cfg(test)]
mod tests;
