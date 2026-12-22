use super::postgres::ddl_lock;
use super::*;
use crate::profile::dsn;

fn scheme_of(spec: &EngineSpec) -> Option<Scheme> {
    match spec.transport {
        Transport::Network { scheme, .. } => Some(scheme),
        Transport::File => None,
    }
}

#[test]
fn every_key_and_alias_names_its_engine() {
    for &id in EngineId::ALL {
        let spec = id.spec();
        assert_eq!(spec.id, id);
        let names = std::iter::once(spec.key).chain(spec.aliases.iter().copied());
        for name in names {
            for written in [name.to_string(), name.to_ascii_uppercase(), mixed_case(name)] {
                match expected(&written) {
                    Expected::One(found) => {
                        assert_eq!(found, id, "{written}");
                        assert_eq!(spec.family, &[id], "{written}");
                    }
                    Expected::Family { named, family } => {
                        assert_eq!(named, id, "{written}");
                        assert!(family.contains(&id), "{written}: {family:?}");
                        assert_eq!(family, spec.family, "{written}");
                        assert!(family.len() > 1, "{written}");
                    }
                    Expected::Unknown(s) => panic!("{written}: unknown {s:?}"),
                }
            }
        }
    }
}

/// `name` with every other ASCII letter upper case.
fn mixed_case(name: &str) -> String {
    name.chars().enumerate().map(|(i, c)| if i % 2 == 0 { c.to_ascii_uppercase() } else { c }).collect()
}

#[test]
fn unknown_names_are_kept_as_written() {
    for name in ["redis", "Redis", "elasticsearch", "sqlite 3", "", " mysql", "mysql ", "postgres9", "my sql"] {
        assert_eq!(expected(name), Expected::Unknown(name.to_string()), "{name:?}");
    }
}

/// `sqlite` and `sqlite3`, in any ASCII case, name SQLite alone: a file has no family.
#[test]
fn sqlite_names_its_engine() {
    for name in ["sqlite", "SQLite", "sqlite3", "SQLITE3"] {
        assert_eq!(expected(name), Expected::One(EngineId::Sqlite), "{name:?}");
    }
}

#[test]
fn the_scheme_and_preset_of_every_driver_string_are_todays() {
    use dsn::Scheme::{MySql as MyScheme, Postgres as PgScheme};
    let pg = Some(Dbms::Postgres);
    let my = Some(Dbms::MySql);
    let table: [(&str, Scheme, Option<Dbms>, Option<&str>); 15] = [
        ("postgres", PgScheme, pg, Some("postgres")),
        ("PostgreSQL", PgScheme, pg, Some("postgres")),
        ("pg", PgScheme, pg, Some("postgres")),
        ("PG", PgScheme, pg, Some("postgres")),
        ("mysql", MyScheme, my, Some("mysql")),
        ("MySQL", MyScheme, my, Some("mysql")),
        ("mariadb", MyScheme, my, Some("mariadb")),
        ("MARIADB", MyScheme, my, Some("mariadb")),
        ("redis", PgScheme, None, None),
        ("Redis", PgScheme, None, None),
        ("elasticsearch", PgScheme, None, None),
        // A file engine's form is not built yet: the URL form of a name no engine serves.
        ("sqlite", PgScheme, Some(Dbms::Sqlite), Some("sqlite")),
        ("sqlite3", PgScheme, Some(Dbms::Sqlite), Some("sqlite")),
        ("", PgScheme, None, None),
        (" mysql", PgScheme, None, None),
    ];
    for (driver, scheme, dbms, form_key) in table {
        let e = expected(driver);
        assert_eq!(e.form_scheme(), scheme, "{driver:?}");
        assert_eq!(e.preset(), dbms, "{driver:?}");
        assert_eq!(e.form_key(), form_key, "{driver:?}");
    }
    assert_eq!(LEGACY_FORM_SCHEME, PgScheme);
}

#[test]
fn a_familys_engines_share_scheme_and_presets() {
    for &id in EngineId::ALL {
        let spec = id.spec();
        assert!(spec.family.contains(&id), "{id:?}");
        assert!(
            spec.preset_key.is_empty() || Dbms::parse(spec.preset_key).is_some(),
            "{id:?}: preset {}",
            spec.preset_key
        );
        for &other in spec.family {
            let o = other.spec();
            assert_eq!(o.family, spec.family, "{id:?} / {other:?}");
            assert_eq!(scheme_of(o), scheme_of(spec), "{id:?} / {other:?}");
            assert_eq!(o.preset_key, spec.preset_key, "{id:?} / {other:?}");
            assert_eq!(o.hierarchy, spec.hierarchy, "{id:?} / {other:?}");
        }
    }
}

#[test]
fn url_schemes_match_the_dsn_parser() {
    let mut all = Vec::new();
    for &id in EngineId::ALL {
        let spec = id.spec();
        for s in spec.url_schemes {
            let parsed = dsn::parse(&format!("{s}://u@h/db")).unwrap_or_else(|e| panic!("{s}: {e:?}"));
            assert_eq!(Some(parsed.scheme), scheme_of(spec), "{s}");
            all.push(*s);
        }
    }
    all.sort_unstable();
    // The schemes `dsn::parse` reads, no more and no fewer.
    assert_eq!(all, ["mariadb", "mongodb", "mssql", "mysql", "postgres", "postgresql", "sqlserver"]);
    assert_eq!(dsn::parse("pg://u@h/db"), Err(dsn::DsnError::Scheme));
}

/// A SQL Server preset's `SET LOCK_TIMEOUT` reads as milliseconds: `-1` waits for ever, `0`
/// not at all, and any other form is not known.
#[test]
fn sql_server_lock_timeout_reads_as_milliseconds() {
    use crate::profile::session::Wait;
    use std::time::Duration;
    let settings = EngineId::SqlServer.spec().session.settings();
    assert_eq!(settings.lock_waits, &[("lock_timeout", 0..2)]);
    assert!(settings.idle.is_empty());
    let cases = [
        ("-1", Wait::NoLimit),
        ("0", Wait::Limit(Duration::ZERO)),
        ("5000", Wait::Limit(Duration::from_secs(5))),
        ("2147483647", Wait::Limit(Duration::from_millis(2_147_483_647))),
        ("2147483648", Wait::Unknown),
        ("-2", Wait::Unknown),
        ("+5", Wait::Unknown),
        ("1.5", Wait::Unknown),
        ("'5000'", Wait::Unknown),
        ("", Wait::Unknown),
    ];
    for (value, want) in cases {
        assert_eq!((settings.wait)(value), want, "{value:?}");
    }
}

#[test]
fn versions_parse_only_a_leading_number() {
    let v = |a, b, c| Some(Version::new(a, b, c));
    let table = [
        ("17.2 (Debian 17.2-1.pgdg120+1)", v(17, 2, 0)),
        ("17.2", v(17, 2, 0)),
        ("11.4.13-MariaDB-ubu2404", v(11, 4, 13)),
        ("8.0.36-28", v(8, 0, 36)),
        ("8.4.6", v(8, 4, 6)),
        ("5.5.5-10.6.12-MariaDB", v(5, 5, 5)),
        ("16.4_1", v(16, 4, 0)),
        ("8.0.36+build", v(8, 0, 36)),
        ("16.1(x)", v(16, 1, 0)),
        ("65535.65535.65535", v(65535, 65535, 65535)),
        ("18beta1", None),
        ("17devel", None),
        ("17.2beta1", None),
        ("", None),
        ("17", None),
        ("17.", None),
        ("17.2.", None),
        ("8.0.36.1", None),
        (" 8.0.1", None),
        ("v8.0.1", None),
        ("99999.0.0", None),
        ("8.65536.0", None),
        ("+8.0.1", None),
        ("8.+0.1", None),
        ("8.0.+1", None),
        ("8..1", None),
        ("-8.0.1", None),
        ("\u{FF18}.0.1", None),
    ];
    for (text, want) in table {
        assert_eq!(Version::parse(text), want, "{text:?}");
    }
}

#[test]
fn versions_compare_by_number() {
    let order = [Version::new(8, 0, 9), Version::new(8, 0, 16), Version::new(8, 1, 0), Version::new(10, 0, 0)];
    for pair in order.windows(2) {
        assert!(pair[0] < pair[1], "{:?} < {:?}", pair[0], pair[1]);
    }
    assert_eq!(Version::parse("8.0.16"), Some(Version::new(8, 0, 16)));
}

#[test]
fn the_engine_of_facts_is_its_detail() {
    let facts = |detail| ServerFacts {
        version: Fact::Unknown(Why::VersionUnknown),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Unknown(Why::NotChecked),
        detail,
    };
    let my = MyFacts::new(Version::new(8, 4, 6), EngineId::MySql);
    assert_eq!(facts(EngineFacts::Postgres(PgFacts::default())).engine(), EngineId::Postgres);
    assert_eq!(facts(EngineFacts::MySql(my.clone())).engine(), EngineId::MySql);
    assert_eq!(facts(EngineFacts::MariaDb(my)).engine(), EngineId::MariaDb);
    assert_eq!(facts(EngineFacts::MongoDb(MongoFacts::default())).engine(), EngineId::MongoDb);
}

/// The facts of a server reached directly whose greeting and version line agree: `engine` at
/// `version`.
fn agreeing(engine: EngineId, version: Version) -> ServerFacts {
    let my = MyFacts::new(version, engine);
    ServerFacts {
        version: Fact::Known(version),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail: match engine {
            EngineId::Postgres => EngineFacts::Postgres(PgFacts::default()),
            EngineId::MySql => EngineFacts::MySql(my),
            EngineId::MariaDb => EngineFacts::MariaDb(my),
            EngineId::Sqlite => EngineFacts::Sqlite(SqliteFacts::default()),
            EngineId::SqlServer => EngineFacts::SqlServer(MssqlFacts::default()),
            EngineId::MongoDb => EngineFacts::MongoDb(MongoFacts::default()),
        },
    }
}

#[test]
fn every_spec_answers_dollar_quotes_as_the_greeting_did() {
    use crate::sql::dialect::DollarQuotes::{NotRead, Read};
    // Each server, and what its greeting said: MySQL from 8.1.0 on reads them, MySQL 8.0 and
    // MariaDB do not; PostgreSQL always does.
    let table = [
        (EngineId::MySql, Version::new(8, 0, 36), NotRead),
        (EngineId::MySql, Version::new(8, 1, 0), Read),
        (EngineId::MySql, Version::new(8, 4, 6), Read),
        (EngineId::MariaDb, Version::new(11, 4, 13), NotRead),
        (EngineId::Postgres, Version::new(17, 2, 0), Read),
    ];
    for (engine, version, want) in table {
        let facts = agreeing(engine, version);
        assert_eq!(engine.spec().text.dollar_quotes(&facts), want, "{engine:?} {version:?}");
        // The family's engines share the rule: the greeting decides, not the spec asked.
        if engine != EngineId::Postgres {
            for other in [EngineId::MySql, EngineId::MariaDb] {
                assert_eq!(other.spec().text.dollar_quotes(&facts), want, "{other:?} on {engine:?} {version:?}");
            }
        }
    }
}

/// The facts of a MySQL-family session whose greeting names `greeting` at `handshake` and whose
/// `VERSION()` line is `line` (`None`: not read), reached as `topology` says: the engine is the
/// one the line names, as the driver reads it.
fn reported(greeting: EngineId, handshake: Version, line: Option<&str>, topology: Fact<Topology>) -> ServerFacts {
    let my = MyFacts::new(handshake, greeting);
    let engine = match line {
        Some(l) if mysql_family::line_names_mariadb(l) => EngineId::MariaDb,
        Some(_) => EngineId::MySql,
        None => greeting,
    };
    ServerFacts {
        version: Version::parse(line.unwrap_or_default()).map_or(Fact::Unknown(Why::VersionUnknown), Fact::Known),
        version_text: line.map(str::to_string),
        provider: Fact::Unknown(Why::NotChecked),
        topology,
        detail: match engine {
            EngineId::MariaDb => EngineFacts::MariaDb(my),
            EngineId::MySql | EngineId::Postgres | EngineId::Sqlite | EngineId::SqlServer | EngineId::MongoDb => {
                EngineFacts::MySql(my)
            }
        },
    }
}

/// Each of the server's two reports gives a dollar-quote answer: the greeting (its engine and
/// number) and the `VERSION()` line (the engine it names and the number it starts with). MySQL
/// from 8.1.0 on reads them; MySQL before 8.1.0 and MariaDB (whatever its number) do not; a
/// MySQL line without a number gives no answer. The session's answer is the one they give when
/// they agree (or the greeting's, when only it gives one and the line names its engine), and
/// not known when the two differ or a line of the other engine gives none. How the
/// session reaches the server plays no part, and every spec of the family answers alike.
#[test]
fn dollar_quotes_follow_the_facts() {
    use crate::sql::dialect::DollarQuotes::{self, NotKnown, NotRead, Read};
    let greetings = [
        (EngineId::MySql, Version::new(8, 0, 36)),
        (EngineId::MySql, Version::new(8, 1, 0)),
        (EngineId::MySql, Version::new(8, 4, 6)),
        (EngineId::MariaDb, Version::new(10, 6, 12)),
        (EngineId::MariaDb, Version::new(11, 4, 13)),
    ];
    // Each line, and its answer.
    let lines: [(&str, Option<DollarQuotes>); 11] = [
        ("8.0.36", Some(NotRead)),
        ("8.0.40-log", Some(NotRead)),
        ("8.1.0", Some(Read)),
        ("8.4.6", Some(Read)),
        ("9.1.0-commercial", Some(Read)),
        ("10.6.12-MariaDB", Some(NotRead)),
        ("11.4.13-MariaDB-ubu2404", Some(NotRead)),
        ("5.5.5-10.6.12-MariaDB", Some(NotRead)),
        ("1", None),
        ("8.0.mysql_aurora.3.04.0", None),
        // MariaDB reads none whatever its number: its line answers without one.
        ("MariaDB-custom", Some(NotRead)),
    ];
    let greeted = |engine: EngineId, v: Version| match engine {
        EngineId::MySql if v >= Version::new(8, 1, 0) => Read,
        EngineId::MySql
        | EngineId::MariaDb
        | EngineId::Postgres
        | EngineId::Sqlite
        | EngineId::SqlServer
        | EngineId::MongoDb => NotRead,
    };
    let topologies = [
        Fact::Known(Topology::Direct),
        Fact::Known(Topology::Pooled),
        Fact::Unknown(Why::NotChecked),
        Fact::Unknown(Why::EnginesDisagree),
    ];
    for (engine, handshake) in greetings {
        let by_greeting = greeted(engine, handshake);
        for (line, by_line) in lines {
            let line_engine = if mysql_family::line_names_mariadb(line) { EngineId::MariaDb } else { EngineId::MySql };
            let want = match by_line {
                Some(answer) if answer != by_greeting => NotKnown,
                Some(_) => by_greeting,
                // A MySQL line without a number behind a MariaDB greeting: no answer to set
                // against the greeting's, which is another engine's.
                None if line_engine != engine => NotKnown,
                None => by_greeting,
            };
            for topology in &topologies {
                let facts = reported(engine, handshake, Some(line), topology.clone());
                for spec in [EngineId::MySql, EngineId::MariaDb] {
                    let got = spec.spec().text.dollar_quotes(&facts);
                    assert_eq!(got, want, "{spec:?}: greeting {engine:?} {handshake:?}, line {line:?}, {topology:?}");
                }
            }
        }
        // No line read: the greeting's answer.
        let facts = reported(engine, handshake, None, Fact::Unknown(Why::NotChecked));
        assert_eq!(facts.engine().spec().text.dollar_quotes(&facts), by_greeting, "{engine:?} {handshake:?}");
    }
    // The cases by name. A pooler whose reports agree, and a direct session whose own-id
    // check failed: the greeting's answer, as before.
    let v84 = Version::new(8, 4, 6);
    for topology in [Fact::Known(Topology::Pooled), Fact::Unknown(Why::NotChecked)] {
        let f = reported(EngineId::MySql, v84, Some("8.4.6"), topology);
        assert_eq!(f.engine().spec().text.dollar_quotes(&f), Read);
    }
    // A line without a number (version unknown): the greeting's answer.
    let f = reported(EngineId::MySql, v84, Some("8.0.mysql_aurora.3.04.0"), Fact::Known(Topology::Direct));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), Read);
    // A line of the other engine without a number: MariaDB's answers all the same, MySQL's
    // gives no answer, so the greeting's is not taken for it.
    let f = reported(EngineId::MySql, v84, Some("MariaDB-custom"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotKnown);
    let f =
        reported(EngineId::MySql, Version::new(8, 0, 36), Some("MariaDB-custom"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotRead);
    let f = reported(
        EngineId::MariaDb,
        Version::new(11, 4, 13),
        Some("8.0.mysql_aurora.3.04.0"),
        Fact::Unknown(Why::EnginesDisagree),
    );
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotKnown);
    // Numbers that disagree: not known only across 8.1.0.
    let f = reported(EngineId::MySql, Version::new(8, 0, 36), Some("8.4.6"), Fact::Known(Topology::Direct));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotKnown);
    let f = reported(EngineId::MySql, Version::new(8, 1, 0), Some("8.4.6"), Fact::Known(Topology::Direct));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), Read);
    // Engines that disagree: not known only when their answers differ.
    let f = reported(EngineId::MariaDb, Version::new(11, 4, 13), Some("8.4.6"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotKnown);
    let f = reported(EngineId::MySql, v84, Some("11.4.13-MariaDB"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotKnown);
    let f = reported(EngineId::MariaDb, Version::new(11, 4, 13), Some("8.0.36"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotRead);
    let f =
        reported(EngineId::MySql, Version::new(8, 0, 36), Some("11.4.13-MariaDB"), Fact::Unknown(Why::EnginesDisagree));
    assert_eq!(f.engine().spec().text.dollar_quotes(&f), NotRead);
    // PostgreSQL reads them, whatever it says.
    let pg = agreeing(EngineId::Postgres, Version::new(17, 2, 0));
    assert_eq!(EngineId::Postgres.spec().text.dollar_quotes(&pg), Read);
}

#[test]
fn rules_answer_the_language_before_and_after_the_server_said() {
    use crate::sql::dialect::{Dialect, Language, MySqlMode};
    use crate::sql::risk::Classifier;
    use std::sync::Arc;
    let pg = Language::Sql(Dialect::Postgres);
    let my = Language::Sql(Dialect::MySql(MySqlMode::default()));
    let maria = Language::Sql(Dialect::MariaDb(MySqlMode { ansi_quotes: true, ..MySqlMode::default() }));
    let family = expected("mysql");
    assert_eq!(Rules::Unbound.language(), pg);
    assert_eq!(Rules::Unbound.language().sql_dialect(), Some(UNBOUND_TAB_DIALECT));
    // Before the server said: the last language said of an expected engine, else the driver's.
    let before = |expected: &Expected, last| Rules::Expected { expected: expected.clone(), last, driver: my };
    assert_eq!(before(&family, None).language(), my);
    assert_eq!(before(&family, Some(maria)).language(), maria);
    assert_eq!(before(&expected("postgres"), Some(maria)).language(), my, "not an engine it expects");
    assert_eq!(before(&expected("redis"), Some(pg)).language(), my, "no engine serves it");
    // Once it said: the language it was given, whatever the facts.
    let facts = Arc::new(agreeing(EngineId::MySql, Version::new(8, 4, 6)));
    assert_eq!(Rules::Server { facts, language: maria }.language(), maria);
    // A fresh classifier of that language, as `Classifier::new` builds it.
    for lang in [pg, my, maria] {
        let rules = Rules::Expected { expected: family.clone(), last: None, driver: lang };
        assert_eq!(rules.classifier(), Classifier::new(lang), "{lang:?}");
    }
}

#[test]
fn ddl_locks_are_said_only_where_the_documentation_gives_them() {
    use DdlLock::*;
    let ex = |n: &str| Some(Exclusive(n.to_string()));
    let kept = |n: &str| Some(Kept(n.to_string()));
    for (sql, want) in [
        ("ALTER TABLE shop.users ADD COLUMN zz int", ex("shop.users")),
        ("ALTER TABLE shop.users ADD zz int", ex("shop.users")),
        ("ALTER TABLE IF EXISTS ONLY shop.users DROP COLUMN zz", ex("shop.users")),
        ("ALTER TABLE t DROP CONSTRAINT c", ex("t")),
        ("ALTER TABLE t ALTER COLUMN a TYPE bigint", ex("t")),
        ("alter table t alter a set data type bigint", ex("t")),
        ("ALTER TABLE t ALTER COLUMN a SET NOT NULL", ex("t")),
        ("ALTER TABLE t ALTER COLUMN a DROP NOT NULL", ex("t")),
        ("ALTER TABLE t RENAME TO u", ex("t")),
        ("ALTER TABLE t RENAME COLUMN a TO b", ex("t")),
        ("ALTER TABLE t OWNER TO me", ex("t")),
        ("ALTER TABLE t SET TABLESPACE fast", ex("t")),
        ("ALTER TABLE t SET UNLOGGED", ex("t")),
        ("ALTER TABLE p DETACH PARTITION p1", ex("p")),
        ("ALTER TABLE \"Mixed\".\"T\" ADD c int", ex("\"Mixed\".\"T\"")),
        // Commas inside parentheses are one action.
        ("ALTER TABLE t ADD COLUMN c numeric(10,2)", ex("t")),
        ("ALTER TABLE t ADD COLUMN c int DEFAULT f(a, b)", ex("t")),
        ("ALTER TABLE t ALTER COLUMN c TYPE numeric(12, 4)", ex("t")),
        ("DROP TABLE IF EXISTS shop.reviews", ex("shop.reviews")),
        ("DROP VIEW v", ex("v")),
        ("DROP MATERIALIZED VIEW mv", ex("mv")),
        ("DROP SEQUENCE s", ex("s")),
        ("TRUNCATE shop.orders", ex("shop.orders")),
        ("TRUNCATE TABLE ONLY shop.orders", ex("shop.orders")),
        ("DROP INDEX shop.users_name_idx", Some(DropIndex("shop.users_name_idx".into()))),
        ("CREATE INDEX i ON shop.users (name)", Some(Share("shop.users".into()))),
        ("CREATE UNIQUE INDEX i ON ONLY t (a)", Some(Share("t".into()))),
        // Other modes, or not one action: a lock is kept, which one is not said.
        ("ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES u", kept("t")),
        ("ALTER TABLE t ADD PRIMARY KEY (a)", kept("t")),
        ("ALTER TABLE t VALIDATE CONSTRAINT c", kept("t")),
        ("ALTER TABLE t SET (fillfactor = 70)", kept("t")),
        ("ALTER TABLE t ALTER COLUMN a SET STATISTICS 100", kept("t")),
        ("ALTER TABLE t ALTER COLUMN a SET DEFAULT 1", kept("t")),
        ("ALTER TABLE t ENABLE TRIGGER x", kept("t")),
        ("ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN (1)", kept("p")),
        ("ALTER TABLE p DETACH PARTITION p1 FINALIZE", kept("p")),
        ("ALTER TABLE t ADD COLUMN a int, ADD COLUMN b int", kept("t")),
        ("ALTER TABLE t ADD COLUMN a numeric(10,2), DROP COLUMN b", kept("t")),
        ("ALTER INDEX i RENAME TO j", kept("i")),
        ("ALTER VIEW v RENAME TO w", kept("v")),
        ("ALTER MATERIALIZED VIEW mv RENAME TO m2", kept("mv")),
        // No note.
        ("ALTER TABLE ALL IN TABLESPACE a SET TABLESPACE b", None),
        ("CREATE TABLE zz (id int)", None),
        ("CREATE INDEX CONCURRENTLY i ON t (a)", None),
        ("REINDEX TABLE t", None),
        ("CLUSTER t", None),
        ("COMMENT ON TABLE t IS 'x'", None),
    ] {
        assert_eq!(ddl_lock(sql), want, "{sql}");
    }
}

/// Whether a statement can be stopped on the server, per engine: always on PostgreSQL (a cancel
/// request); on MySQL and MariaDB only once the server listed the session's marker on its own id
/// (the cancel's connection names the session by it), and never with `performance_schema` off,
/// which is the reason said first. On agreeing and disagreeing reports alike.
#[test]
fn server_cancel_on_every_engine() {
    let off = Fact::No(Why::FeatureOff(Feature::PerformanceSchema));
    let unconfirmed = Fact::No(Why::MarkerUnconfirmed);
    let pg = agreeing(EngineId::Postgres, Version::new(17, 2, 0));
    assert_eq!(EngineId::Postgres.spec().cancel.server_cancel(&pg), Fact::Known(()));
    for (engine, version) in [(EngineId::MySql, Version::new(8, 4, 6)), (EngineId::MariaDb, Version::new(11, 4, 13))] {
        for (ps, marker, want) in [
            (Fact::Known(()), Fact::Known(()), Fact::Known(())),
            (Fact::Known(()), unconfirmed.clone(), unconfirmed.clone()),
            (Fact::Unknown(Why::NotChecked), unconfirmed.clone(), unconfirmed.clone()),
            (Fact::Unknown(Why::NotChecked), Fact::Known(()), Fact::Known(())),
            (off.clone(), unconfirmed.clone(), off.clone()),
            (off.clone(), Fact::Unknown(Why::NotChecked), off.clone()),
            (Fact::Known(()), Fact::Unknown(Why::NotChecked), Fact::Unknown(Why::NotChecked)),
        ] {
            let mut f = agreeing(engine, version);
            if let EngineFacts::MySql(my) | EngineFacts::MariaDb(my) = &mut f.detail {
                my.performance_schema = ps.clone();
                my.marker = marker.clone();
            }
            let what = format!("{engine:?} {ps:?} {marker:?}");
            assert_eq!(engine.spec().cancel.server_cancel(&f), want, "{what}");
            // The greeting naming the other engine changes nothing.
            if let EngineFacts::MySql(my) | EngineFacts::MariaDb(my) = &mut f.detail {
                my.greeting = if engine == EngineId::MySql { EngineId::MariaDb } else { EngineId::MySql };
            }
            assert!(f.reports_disagree());
            assert_eq!(engine.spec().cancel.server_cancel(&f), want, "{what}, disagreeing");
        }
    }
    // A greeting's facts say nothing of either until a connection read them.
    let my = MyFacts::new(Version::new(8, 4, 6), EngineId::MySql);
    assert_eq!((my.performance_schema, my.marker), (Fact::Unknown(Why::NotChecked), Fact::Unknown(Why::NotChecked)));
}

/// Whether one or all of identical rows may be offered, per engine: always on PostgreSQL; on
/// MySQL only when both sessions said what their server is, report one engine at one known
/// version, and the applying session takes the format used, the first failing cause given;
/// MariaDB's choice is asked in `mariadb_edits_hold_on_an_unknown_version`.
#[test]
fn duplicates_choice_on_every_engine() {
    use crate::driver::{EditFormat, MySqlEdit};
    let pg = EngineId::Postgres.spec().edit.clone();
    let Fact::Known(pg) = pg else { panic!("PostgreSQL takes edits") };
    let my846 = agreeing(EngineId::MySql, Version::new(8, 4, 6));
    for (a, b) in [(None, None), (Some(&my846), None), (None, Some(&my846)), (Some(&my846), Some(&my846))] {
        assert_eq!(pg.duplicates_choice(a, b, EditFormat::Postgres), Fact::Known(()));
    }
    let Fact::Known(my) = EngineId::MySql.spec().edit.clone() else { panic!("MySQL takes edits") };
    let f = EditFormat::MySql(MySqlEdit { nowait: true });
    let with_version = |v: Fact<Version>| ServerFacts { version: v, ..my846.clone() };
    let disagreeing = {
        let mut x = my846.clone();
        if let EngineFacts::MySql(m) = &mut x.detail {
            m.greeting = EngineId::MariaDb;
        }
        x
    };
    let maria = agreeing(EngineId::MariaDb, Version::new(8, 4, 6));
    let my847 = agreeing(EngineId::MySql, Version::new(8, 4, 7));
    let my8015 = agreeing(EngineId::MySql, Version::new(8, 0, 15));
    let unknown = with_version(Fact::Unknown(Why::VersionUnknown));
    let versions = with_version(Fact::Unknown(Why::VersionsDisagree));
    let engines = with_version(Fact::Unknown(Why::EnginesDisagree));
    let not_checked = Fact::Unknown(Why::NotChecked);
    let differ = Fact::No(Why::SessionsDiffer);
    let rows: [(Option<&ServerFacts>, Option<&ServerFacts>, EditFormat, Support); 16] = [
        (Some(&my846), Some(&my846), f, Fact::Known(())),
        (None, Some(&my846), f, not_checked.clone()),
        (Some(&my846), None, f, not_checked.clone()),
        (Some(&unknown), Some(&my846), f, not_checked.clone()),
        (Some(&my846), Some(&unknown), f, not_checked.clone()),
        (Some(&my846), Some(&my847), f, differ.clone()),
        (Some(&my8015), Some(&my846), f, differ.clone()),
        (Some(&maria), Some(&my846), f, differ.clone()),
        (Some(&disagreeing), Some(&my846), f, differ.clone()),
        (Some(&my846), Some(&disagreeing), f, differ.clone()),
        (Some(&versions), Some(&my846), f, differ.clone()),
        (Some(&my846), Some(&versions), f, differ.clone()),
        (Some(&engines), Some(&my846), f, differ.clone()),
        (Some(&my846), Some(&engines), f, differ.clone()),
        (Some(&my8015), Some(&my8015), f, Fact::No(Why::VersionTooOld { needed: Version::new(8, 0, 17) })),
        (Some(&my846), Some(&my846), EditFormat::MySql(MySqlEdit { nowait: false }), Fact::No(Why::EditFormatDiffers)),
    ];
    for (i, (read, applies, format, want)) in rows.into_iter().enumerate() {
        assert_eq!(my.duplicates_choice(read, applies, format), want, "row {i}");
    }
}

/// Every SQL engine of the registry writes a table's filter by its own rules; MongoDB says
/// `NotBuilt` in Phase 1.
#[test]
fn the_filter_group_is_known_on_every_engine() {
    for &id in EngineId::ALL {
        if id == EngineId::MongoDb {
            assert!(matches!(id.spec().filter, Fact::No(Why::NotBuilt)), "{id:?}");
            continue;
        }
        let family = match id {
            EngineId::Postgres | EngineId::Sqlite | EngineId::SqlServer => false,
            EngineId::MySql | EngineId::MariaDb => true,
            EngineId::MongoDb => unreachable!(),
        };
        let Fact::Known(rules) = id.spec().filter else { panic!("{id:?}: a table's filter is written there") };
        let syntax = rules.syntax();
        assert_eq!((syntax.numbers_as_doubles, syntax.zoned_instants), (family, family), "{id:?}");
    }
}

#[test]
fn mysql_quotes_the_text_from_where_it_stopped() {
    use super::mysql_family::mysql_near;
    let m = "ERROR 1064 (42000): You have an error in your SQL syntax; check the manual that corresponds to \
             your MySQL server version for the right syntax to use near 'name = 'x')' at line 1";
    assert_eq!(mysql_near(m), Some("name = 'x')"));
    assert_eq!(mysql_near("ERROR 1064 (42000): ... near '' at line 1"), None, "nothing quoted");
    assert_eq!(mysql_near("ERROR 1054 (42S22): Unknown column 'x' in 'where clause'"), None);
}

/// The plan group of each engine on every shape of a session's facts (§13.7: an unknown
/// version): PostgreSQL gives its JSON whatever its version and however it is reached; MySQL's
/// rules read the version when it is known, else the greeting's number, so a session whose
/// version is not known keeps the plan its greeting gives; MariaDB gives none the app reads.
/// [`plan_of`] asks the group of the greeting's engine, whichever engine the line names.
#[test]
fn the_plan_group_answers_every_facts_shape() {
    let tree = Fact::Known(ExplainFormat::MySqlTree);
    let too_old = Fact::No(Why::VersionTooOld { needed: Version::new(8, 0, 16) });
    let Fact::Known(mysql) = EngineId::MySql.spec().plan else { panic!("MySQL gives a plan") };
    let unknown = [Why::VersionUnknown, Why::VersionsDisagree, Why::EnginesDisagree];
    for (handshake, want) in [(Version::new(8, 0, 15), too_old), (Version::new(8, 0, 16), tree)] {
        let known = agreeing(EngineId::MySql, handshake);
        assert_eq!(mysql.format(&known), want, "{handshake:?}");
        assert_eq!(plan_of(&known), want, "{handshake:?}");
        for why in &unknown {
            for detail in [
                EngineFacts::MySql(MyFacts::new(handshake, EngineId::MySql)),
                EngineFacts::MariaDb(MyFacts::new(handshake, EngineId::MySql)),
            ] {
                let f =
                    ServerFacts { version: Fact::Unknown(why.clone()), detail, ..agreeing(EngineId::MySql, handshake) };
                assert_eq!(mysql.format(&f), want, "{handshake:?} {why:?} {}", f.engine().spec().key);
                assert_eq!(plan_of(&f), want, "{handshake:?} {why:?} {}", f.engine().spec().key);
            }
        }
    }
    // PostgreSQL: a version that does not parse, reached through a pooler.
    let Fact::Known(pg) = EngineId::Postgres.spec().plan else { panic!("PostgreSQL gives a plan") };
    for line in ["18beta1", "17devel", "17.2"] {
        for topology in [Fact::Known(Topology::Direct), Fact::Known(Topology::Pooled), Fact::Unknown(Why::NotChecked)] {
            let f = ServerFacts {
                version: Version::parse(line).map_or(Fact::Unknown(Why::VersionUnknown), Fact::Known),
                version_text: Some(line.to_string()),
                topology: topology.clone(),
                ..agreeing(EngineId::Postgres, Version::new(17, 2, 0))
            };
            assert_eq!(pg.format(&f), Fact::Known(PG_PLAN), "{line} {topology:?}");
            assert_eq!(plan_of(&f), Fact::Known(PG_PLAN), "{line} {topology:?}");
        }
    }
    assert_eq!(PG_PLAN, ExplainFormat::PostgresJson);
    // MariaDB: its JSON, whatever the version; a MariaDB greeting answers it even when the line
    // names MySQL.
    let maria = Version::new(11, 4, 5);
    let lines_mysql = ServerFacts {
        version: Fact::Unknown(Why::EnginesDisagree),
        detail: EngineFacts::MySql(MyFacts::new(maria, EngineId::MariaDb)),
        ..agreeing(EngineId::MariaDb, maria)
    };
    for f in [agreeing(EngineId::MariaDb, maria), lines_mysql] {
        assert_eq!(plan_of(&f), Fact::Known(ExplainFormat::MariaDbJson), "{}", f.engine().spec().key);
    }
    // MySQL's rules never answer for PostgreSQL's facts.
    assert_eq!(
        mysql.format(&agreeing(EngineId::Postgres, Version::new(17, 2, 0))),
        Fact::Unknown(Why::EnginesDisagree)
    );
}

/// Before a server said what it is, each engine's plan is asked in the format a server of that
/// engine gives on a version the app supports: MariaDB's JSON on MariaDB, never MySQL's tree;
/// `None` on MongoDB where plans are not built yet.
#[test]
fn the_plan_before_facts_is_the_engines_own() {
    let supported = |e: EngineId| match e {
        EngineId::Postgres => Version::new(17, 2, 0),
        EngineId::MySql => Version::new(8, 4, 6),
        EngineId::MariaDb => Version::new(11, 4, 5),
        EngineId::Sqlite => Version::new(3, 46, 0),
        EngineId::SqlServer => Version::new(16, 0, 0),
        EngineId::MongoDb => Version::new(8, 0, 0),
    };
    for &e in EngineId::ALL {
        if e == EngineId::MongoDb {
            assert_eq!(plan_of(&agreeing(e, supported(e))), Fact::No(Why::NotBuilt));
            assert_eq!(plan_before_facts(e), None);
            continue;
        }
        let Fact::Known(format) = plan_of(&agreeing(e, supported(e))) else { panic!("{e:?} gives a plan") };
        assert_eq!(plan_before_facts(e), Some(format), "{e:?}");
    }
    assert_eq!(plan_before_facts(EngineId::MariaDb), Some(ExplainFormat::MariaDbJson));
}

/// Each format a monitor's probe gives names its engine, whose monitor group is known and reads
/// it.
#[test]
fn the_monitor_group_is_known_where_a_format_exists() {
    use crate::monitor::{MonitorFormat, MySqlMonitor, PgMonitor, Readable, Route};
    let pg = MonitorFormat::Postgres(PgMonitor {
        version: 170011,
        superuser: false,
        read_all_stats: true,
        signal_backend: false,
        flavour: Provider::AmazonRds,
        route: Route::Direct,
    });
    let my = MonitorFormat::MySql(MySqlMonitor {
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
        flavour: Provider::AzureDatabase,
    });
    let mariadb = MonitorFormat::MariaDb(crate::monitor::MariaDbMonitor {
        version: 110413,
        performance_schema: false,
        user: "zz_admin".into(),
        process: Readable::Yes,
        innodb_trx: Readable::Yes,
        metadata_locks: Readable::Unknown,
        statements: Readable::Unknown,
        threads: Readable::Yes,
        unconfirmed: false,
        flavour: Provider::AmazonRds,
    });
    for (format, engine, flavour) in [
        (&pg, EngineId::Postgres, Provider::AmazonRds),
        (&my, EngineId::MySql, Provider::AzureDatabase),
        (&mariadb, EngineId::MariaDb, Provider::AmazonRds),
    ] {
        assert_eq!((format.engine(), format.flavour()), (engine, flavour));
        let Fact::Known(group) = &engine.spec().monitor else { panic!("{engine:?} has no monitor rules") };
        let rules = format.rules().unwrap_or_else(|w| panic!("{engine:?}: {w:?}"));
        assert!(std::ptr::eq(rules.routes(), group.routes()), "{engine:?}");
        assert!(rules.reads(format), "{engine:?}");
    }
    // Each engine's rules read its own format only.
    assert!(!super::MARIADB_MONITOR.reads(&pg) && !super::MARIADB_MONITOR.reads(&my));
}

/// A PostgreSQL session says no plan format and no edits of its server (its driver's answer
/// holds); a MySQL-family session says those of its greeting's engine at its greeting's number,
/// whichever engine the facts name (MariaDB's line under MySQL's greeting below).
#[test]
fn said_words_are_the_greetings_engines() {
    let facts = |detail| ServerFacts {
        version: Fact::Unknown(Why::EnginesDisagree),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Unknown(Why::NotChecked),
        detail,
    };
    assert_eq!(said_words(&facts(EngineFacts::Postgres(PgFacts::default()))), None);
    assert_eq!(said_words(&facts(EngineFacts::MongoDb(MongoFacts::default()))), None);
    let mysql = MyFacts::new(Version::new(8, 4, 6), EngineId::MySql);
    let edits = EditFormat::MySql(crate::driver::MySqlEdit { nowait: true });
    let tree_and_edits = Some((Some(ExplainFormat::MySqlTree), Some(edits)));
    assert_eq!(said_words(&facts(EngineFacts::MariaDb(mysql.clone()))), tree_and_edits);
    assert_eq!(said_words(&facts(EngineFacts::MySql(mysql))), tree_and_edits);
    let mariadb = MyFacts::new(Version::new(11, 4, 5), EngineId::MariaDb);
    let maria = Some((Some(ExplainFormat::MariaDbJson), Some(EditFormat::MariaDb)));
    assert_eq!(said_words(&facts(EngineFacts::MySql(mariadb.clone()))), maria);
    assert_eq!(said_words(&facts(EngineFacts::MariaDb(mariadb))), maria);
}

/// A `mariadb` profile reads MariaDB's own spec before it connects: its language and its form
/// row; it still admits either engine of the family, and its presets stay the family's.
#[test]
fn a_mariadb_profile_reads_mariadbs_spec_before_connect() {
    use crate::sql::dialect::{Dialect, Language, MySqlMode};
    let m = expected("mariadb");
    assert_eq!(m.language(), Language::Sql(Dialect::MariaDb(MySqlMode::default())));
    assert_eq!(m.form_key(), Some("mariadb"));
    assert!(m.admits(EngineId::MySql) && m.admits(EngineId::MariaDb), "the server still decides");
    assert_eq!(m.preset(), Some(Dbms::MySql));
    assert_eq!(m.form_scheme(), Scheme::MySql);
}

/// A `mysql` profile reads MySQL's spec before it connects, as before.
#[test]
fn a_mysql_profile_is_unchanged() {
    use crate::sql::dialect::{Dialect, Language, MySqlMode};
    let m = expected("mysql");
    assert_eq!(m.language(), Language::Sql(Dialect::MySql(MySqlMode::default())));
    assert_eq!(m.form_key(), Some("mysql"));
    assert!(m.admits(EngineId::MySql) && m.admits(EngineId::MariaDb));
    assert_eq!(m.preset(), Some(Dbms::MySql));
    assert_eq!(m.form_scheme(), Scheme::MySql);
}

/// MariaDB's edits are its own writer on every version, known or not (its form needs nothing a
/// supported version lacks); the choice among identical rows asks what MySQL's does, the
/// sessions' versions first.
#[test]
fn mariadb_edits_hold_on_an_unknown_version() {
    let Fact::Known(rules) = EngineId::MariaDb.spec().edit else { panic!("MariaDB takes edits") };
    let facts = |version: Fact<Version>| ServerFacts {
        version,
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail: EngineFacts::MariaDb(MyFacts::new(Version::new(11, 4, 13), EngineId::MariaDb)),
    };
    let known = facts(Fact::Known(Version::new(11, 4, 13)));
    let old = facts(Fact::Known(Version::new(10, 6, 0)));
    let unknown = facts(Fact::Unknown(Why::VersionUnknown));
    let differ = facts(Fact::Unknown(Why::VersionsDisagree));
    for f in [&known, &old, &unknown, &differ] {
        assert_eq!(rules.writer(f), Fact::Known(EditFormat::MariaDb), "{:?}", f.version);
    }
    let maria = EditFormat::MariaDb;
    assert_eq!(rules.duplicates_choice(Some(&known), Some(&known), maria), Fact::Known(()));
    assert_eq!(rules.duplicates_choice(Some(&old), Some(&old), maria), Fact::Known(()));
    assert_eq!(rules.duplicates_choice(Some(&unknown), Some(&known), maria), Fact::Unknown(Why::NotChecked));
    assert_eq!(rules.duplicates_choice(Some(&differ), Some(&differ), maria), Fact::No(Why::SessionsDiffer));
    assert_eq!(rules.duplicates_choice(None, Some(&known), maria), Fact::Unknown(Why::NotChecked));
    let mysql = EditFormat::MySql(crate::driver::MySqlEdit { nowait: true });
    assert_eq!(rules.duplicates_choice(Some(&known), Some(&known), mysql), Fact::No(Why::EditFormatDiffers));
}

/// MariaDB's plans are its JSON on every version of a server whose greeting names MariaDB,
/// known or not (`EXPLAIN FORMAT=JSON` is older than every supported version).
#[test]
fn mariadb_plans_hold_on_an_unknown_version() {
    let Fact::Known(rules) = EngineId::MariaDb.spec().plan else { panic!("MariaDB gives plans") };
    for version in [
        Fact::Known(Version::new(11, 4, 13)),
        Fact::Known(Version::new(10, 6, 0)),
        Fact::Unknown(Why::VersionUnknown),
        Fact::Unknown(Why::VersionsDisagree),
        Fact::Unknown(Why::EnginesDisagree),
    ] {
        let f = ServerFacts {
            version: version.clone(),
            version_text: None,
            provider: Fact::Unknown(Why::NotChecked),
            topology: Fact::Known(Topology::Direct),
            detail: EngineFacts::MariaDb(MyFacts::new(Version::new(11, 4, 13), EngineId::MariaDb)),
        };
        assert_eq!(rules.format(&f), Fact::Known(ExplainFormat::MariaDbJson), "{version:?}");
        assert_eq!(plan_of(&f), Fact::Known(ExplainFormat::MariaDbJson), "{version:?}");
    }
    for f in [ExplainFormat::MariaDbJson, ExplainFormat::MySqlTree, ExplainFormat::PostgresJson] {
        assert!(f.analyses(), "{f:?}");
    }
}

/// A SQLite table of a text column, as a filter writes for it.
fn sqlite_text_target() -> crate::query::Target {
    use crate::query::{ColumnFacts, ColumnKind, Target};
    Target::new(crate::sql::dialect::Dialect::Sqlite, vec![ColumnFacts::new("name", ColumnKind::Text)])
}

/// SQLite folds the case of ASCII letters only: a pattern without case holding another letter
/// that has a case is refused, saying which column; one without such a letter (Hangul has no
/// case, nor have digits) is written, both sides lower-cased so that `case_sensitive_like`
/// changes nothing.
#[test]
fn a_sqlite_pattern_without_case_takes_only_ascii_letters_with_a_case() {
    use crate::query::{CaseMode, Cond, RenderError, render};
    let t = sqlite_text_target();
    let like = |pattern: &str, case| Cond::Like { col: "name".into(), pattern: pattern.into(), negated: false, case };
    for pattern in ["café%", "%É", "ß", "%Ω%"] {
        assert_eq!(
            render(&like(pattern, CaseMode::Insensitive), &t),
            Err(RenderError::CaseNotAscii("name".into())),
            "{pattern}"
        );
        // With the server's own case the library compares as it does: nothing to refuse.
        assert!(render(&like(pattern, CaseMode::Server), &t).is_ok(), "{pattern}");
    }
    for pattern in ["abc%", "한글%", "%42_", "a\\b%"] {
        let sql = render(&like(pattern, CaseMode::Insensitive), &t).unwrap();
        assert!(sql.starts_with("lower(\"name\") LIKE lower('"), "{sql}");
    }
}

/// Text with a line break or a NUL is written with `char(n)` for it: the filter's text stays on
/// one line, and reads as the same text in a file of any text encoding.
#[test]
fn sqlite_text_with_a_line_break_is_written_on_one_line() {
    use crate::query::{CmpOp, Cond, Value, render};
    let t = sqlite_text_target();
    let eq = |s: &str| Cond::Cmp { col: "name".into(), op: CmpOp::Eq, value: Value::Text(s.into()) };
    assert_eq!(render(&eq("a\nb"), &t).unwrap(), "\"name\" = ('a' || char(10) || 'b')");
    assert_eq!(render(&eq("\r\n'x\0"), &t).unwrap(), "\"name\" = (char(13) || char(10) || '''x' || char(0))");
    assert_eq!(render(&eq("it's"), &t).unwrap(), "\"name\" = 'it''s'");
}

/// A SQLite column whose values are stored as they come (a `STRICT` table's `ANY`, a column
/// declared without a type) may hold the integer `1` and the text `'1'`, both shown `1`: a
/// filter compares none of its values. A numeric affinity converts a literal as it stores it.
#[test]
fn a_sqlite_column_stored_as_it_comes_is_not_compared() {
    use crate::driver::{ColumnMeta, ValueKind};
    let Fact::Known(f) = EngineId::Sqlite.spec().filter else { panic!("SQLite writes filters") };
    let col = |ty: &str| ColumnMeta::new("c".into(), ty.into(), ValueKind::Other, None);
    for ty in ["ANY", "any", ""] {
        assert!(f.compares(&col(ty), false).is_err(), "{ty:?}");
    }
    assert!(f.compares(&col("NUMERIC"), false).is_ok());
}

/// SQL Server: a pattern escapes `[` (T-SQL reads it as the start of a set of characters) as it
/// escapes `%`, `_` and the escape character, and reads back as the condition it was written
/// for; a set the user wrote is kept as written. The NULL-safe inequality, a condition that
/// always holds and text with line breaks are written as every version reads them, on one line.
#[test]
fn sql_server_filters_escape_sets_and_read_back() {
    use crate::query::{
        CaseMode, CmpOp, ColumnFacts, ColumnKind, Cond, Target, Value, like_contains, like_starts_with, recognise,
        render,
    };
    let t = Target::new(
        crate::sql::dialect::Dialect::Mssql,
        vec![ColumnFacts::new("name", ColumnKind::Text), ColumnFacts::new("id", ColumnKind::Number)],
    );
    let like = |pattern: String, case| Cond::Like { col: "name".into(), pattern, negated: false, case };
    let starts = like(like_starts_with("a[b%_c!"), CaseMode::Server);
    let sql = render(&starts, &t).unwrap();
    assert_eq!(sql, "[name] LIKE N'a![b!%!_c!!%' ESCAPE N'!'");
    assert_eq!(recognise(&sql, &t), Some(starts));
    let contains = like(like_contains("x[y]"), CaseMode::Insensitive);
    let sql = render(&contains, &t).unwrap();
    assert_eq!(sql, "LOWER([name]) LIKE LOWER(N'%x![y]%') ESCAPE N'!'");
    assert_eq!(recognise(&sql, &t), Some(contains));
    for set in ["[name] LIKE N'[a-c]%' ESCAPE N'!'", "[name] LIKE N'!![a]' ESCAPE N'!'"] {
        assert!(matches!(recognise(set, &t), Some(Cond::Raw(_))), "{set}");
    }
    let ne = Cond::NotDistinct { col: "id".into(), value: Value::Number("1".into()), negated: true };
    let sql = render(&ne, &t).unwrap();
    assert_eq!(sql, "([id] <> 1 OR [id] IS NULL)");
    assert_eq!(recognise(&sql, &t), Some(ne));
    let eq = Cond::NotDistinct { col: "id".into(), value: Value::Number("1".into()), negated: false };
    assert_eq!(render(&eq, &t).unwrap(), "[id] = 1");
    assert_eq!(render(&Cond::Any(vec![Cond::All(vec![]), Cond::Any(vec![])]), &t).unwrap(), "(1 = 1 OR 1 = 0)");
    let bool_value = Cond::Cmp { col: "id".into(), op: CmpOp::Eq, value: Value::Bool(true) };
    assert_eq!(render(&bool_value, &t).unwrap(), "[id] = 1");
    let text = Cond::Cmp { col: "name".into(), op: CmpOp::Eq, value: Value::Text("a\r\nb\0".into()) };
    assert_eq!(
        render(&text, &t).unwrap(),
        "[name] = (CAST(N'a' AS nvarchar(max)) + NCHAR(13) + NCHAR(10) + N'b' + NCHAR(0))"
    );
}

/// SQL Server reads a date and time written `2026-01-02 03:04:05` for a `datetime` by the
/// session's date format: a value of a date or time column is written as every format reads
/// it alike (`T` before the time, a date alone without dashes); text stays as typed.
#[test]
fn sql_server_dates_read_alike_under_every_date_format() {
    use crate::query::{CmpOp, ColumnFacts, ColumnKind, Cond, Target, Value, render};
    let t = Target::new(
        crate::sql::dialect::Dialect::Mssql,
        vec![ColumnFacts::new("at", ColumnKind::Other), ColumnFacts::new("name", ColumnKind::Text)],
    );
    let eq = |col: &str, v: &str| Cond::Cmp { col: col.into(), op: CmpOp::Eq, value: Value::Text(v.into()) };
    for (value, written) in [
        ("2026-01-02 03:04:05", "N'2026-01-02T03:04:05'"),
        ("2026-01-02 03:04:05.123", "N'2026-01-02T03:04:05.123'"),
        ("2026-01-02 03:04:05.1234567", "N'2026-01-02T03:04:05.1234567'"),
        ("2026-01-02", "N'20260102'"),
        // Read alike already, or no date: as typed.
        ("2026-01-02T03:04:05", "N'2026-01-02T03:04:05'"),
        ("2026-01-02 03:04:05.1234567 +01:00", "N'2026-01-02 03:04:05.1234567 +01:00'"),
        ("03:04:05", "N'03:04:05'"),
        ("2026-1-2", "N'2026-1-2'"),
    ] {
        assert_eq!(render(&eq("at", value), &t).unwrap(), format!("[at] = {written}"), "{value}");
    }
    assert_eq!(render(&eq("name", "2026-01-02"), &t).unwrap(), "[name] = N'2026-01-02'");
}

/// The settings an Apply's refusal says to run keep the pending changes: exactly SQL Server's
/// `SET ANSI_WARNINGS ON` and MySQL's and MariaDB's `SET SESSION sql_notes = 1` forms, never on
/// another engine, and never another setting, value or scope, several statements, or a form
/// with a comment (an executable one runs code) or more in it.
#[test]
fn only_the_settings_an_apply_refusal_names_keep_pending_changes() {
    use crate::sql::dialect::{Dialect, Language, MySqlMode};
    let rules = |id: EngineId| match id.spec().edit {
        Fact::Known(r) => r,
        _ => panic!("{id:?} takes edits"),
    };
    let ms = Language::Sql(Dialect::Mssql);
    for sql in ["SET ANSI_WARNINGS ON", "set ansi_warnings on;", "  SET  ANSI_WARNINGS\nON ; "] {
        assert!(rules(EngineId::SqlServer).keeps_pending(ms, sql), "{sql:?}");
    }
    for sql in [
        "SET ANSI_WARNINGS OFF",
        "SET ANSI_WARNINGS ON; SELECT 1",
        "SET ANSI_WARNINGS ON SELECT 1",
        "SET ANSI_WARNINGS, ANSI_NULLS ON",
        "SET ANSI_WARNINGS ON -- on",
        "/* on */ SET ANSI_WARNINGS ON",
        "SET ANSI_WARNINGS ON;;",
        "SET [ANSI_WARNINGS] ON",
        "SET ARITHABORT ON",
        "",
    ] {
        assert!(!rules(EngineId::SqlServer).keeps_pending(ms, sql), "{sql:?}");
    }
    for (id, d) in [
        (EngineId::MySql, Language::Sql(Dialect::MySql(MySqlMode::default()))),
        (EngineId::MariaDb, Language::Sql(Dialect::MariaDb(MySqlMode { ansi_quotes: true, ..MySqlMode::default() }))),
    ] {
        for sql in [
            "SET SESSION sql_notes = 1",
            "SET sql_notes = 1",
            "set local SQL_NOTES = on;",
            "SET @@sql_notes = 1",
            "SET @@SESSION.sql_notes = ON",
            "SET @@local.sql_notes=1",
        ] {
            assert!(rules(id).keeps_pending(d, sql), "{id:?} {sql:?}");
        }
        for sql in [
            "SET SESSION sql_notes = 0",
            "SET GLOBAL sql_notes = 1",
            "SET @@GLOBAL.sql_notes = 1",
            "SET SESSION sql_notes := 1",
            "SET SESSION sql_notes = 1, sql_mode = ''",
            "SET SESSION sql_notes = 1; DELETE FROM t",
            "SET SESSION sql_notes = 1 /*!, sql_mode = '' */",
            "/*!80000 SET SESSION sql_notes = 1 */",
            "SET SESSION sql_notes = (SELECT 1)",
            "SET SESSION sql_warnings = 1",
            "SET SESSION sql_notes = '1'",
        ] {
            assert!(!rules(id).keeps_pending(d, sql), "{id:?} {sql:?}");
        }
        assert!(!rules(id).keeps_pending(d, "SET ANSI_WARNINGS ON"), "{id:?}: SQL Server's");
    }
    assert!(!rules(EngineId::SqlServer).keeps_pending(ms, "SET SESSION sql_notes = 1"), "MySQL's");
    for (id, d) in
        [(EngineId::Postgres, Language::Sql(Dialect::Postgres)), (EngineId::Sqlite, Language::Sql(Dialect::Sqlite))]
    {
        for sql in ["SET ANSI_WARNINGS ON", "SET SESSION sql_notes = 1", "SET search_path = public"] {
            assert!(!rules(id).keeps_pending(d, sql), "{id:?} {sql:?}");
        }
    }
}

/// Which statements the sessions of a profile may judge differently: on the MySQL family a call
/// one engine has and the other does not, a built-in written with a blank before its
/// parenthesis, and MariaDB's own executable comment; nothing every session judges alike, and
/// nothing on an engine whose sessions read their text one way. Judged on both engines already,
/// only the sql mode is left to tell them apart.
#[test]
fn which_statements_the_sessions_of_a_profile_may_judge_differently() {
    use crate::sql::risk::mysql::Judged::{Own, WithSibling};
    let calls = ["DO BIN_TO_UUID(a)", "SELECT BIN_TO_UUID(a) FROM t", "DO `DATABASE`()"];
    let spaced = ["DO NOW ()", "SELECT COUNT (*) FROM t"];
    let comment = "SELECT 1 /*M! , 2 */";
    let alike = ["SELECT 1", "SELECT count(*), now() FROM t", "INSERT INTO t VALUES (1)", "DROP TABLE t", "COMMIT", ""];
    for key in ["mysql", "mariadb"] {
        let e = expected(key);
        for sql in calls.iter().chain(&spaced).chain([&comment]) {
            assert!(sessions_may_differ(&e, Own, sql), "{key}: {sql}");
        }
        for sql in alike {
            assert!(!sessions_may_differ(&e, Own, sql), "{key}: {sql}");
        }
        for sql in spaced {
            assert!(sessions_may_differ(&e, WithSibling, sql), "{key}: {sql}");
        }
    }
    for key in ["postgres", "sqlite", "sqlserver", "redis"] {
        for sql in calls.iter().chain(&spaced).chain([&comment]).chain(&alike) {
            assert!(!sessions_may_differ(&expected(key), Own, sql), "{key}: {sql}");
        }
    }
}
