//! A MySQL-family session reads the server's own version line (`SELECT VERSION() LIMIT 1`) before
//! anything that depends on the engine, and its facts name the engine that line names: the
//! greeting may be a proxy's. A greeting naming the other engine is not refused: the session
//! says what the greeting implies, as it did before the line was read, with the version and how
//! it reaches the server unknown, and names its settings as the line says (the server runs
//! them). A line that confirms no engine closes the session. Against a real MySQL or MariaDB loaded with `dev/init-mysql/*.sql` (CI runs this file
//! in both jobs), through the test proxy (`my_proxy`), which rewrites the greeting or the version
//! answer.
//!
//! Connection: `DATARIG_TEST_MYSQL_URL` (e.g. `mysql://datarig:datarig@127.0.0.1:53306/shop`).
//! * unset locally  -> each test prints a visible `SKIPPED` line to stderr and returns;
//! * unset with `DATARIG_REQUIRE_MYSQL=1` -> the test fails.
//!
//! The errors are compared by their debug text, which names the variant and its fields.

#[allow(dead_code)]
mod my_proxy;

use datarig_core::driver::{
    ConnectOptions, DbCommand, DbError, DbEvent, Driver, ExportBatch, ExportGuard, PagingMode, PingError, PingInfo,
    Session, SessionRole, TxRule,
};
use datarig_core::driver::{EditFormat, ExplainFormat, MySqlEdit, SessionStatement};
use datarig_core::engine::{EngineId, Fact, ServerFacts, Topology, Version, Why, said_words};
use datarig_core::profile::ConnectionConfig;
use datarig_core::sql::dialect::{Dialect, DollarQuotes, Language};
use datarig_core::sql::risk::repeat::NotRepeatable;
use datarig_driver_mysql::MyDriver;
use my_proxy::{Fault, Proxy, upstream};
use mysql_async::prelude::Queryable;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

const PAGE: usize = 500;

/// What every session and a test connection ask first.
const VERSION_SQL: &str = "SELECT VERSION() LIMIT 1";

/// What every session sends before its settings.
const OPENING: [&str; 1] = [VERSION_SQL];

/// The start of [`VERSION_SQL`], and of the text a test connection asked before it.
const VERSION_START: &str = "SELECT VERSION()";

/// A query session's own start-up statement in these tests.
const STARTUP: &str = "SET @zz_x8_startup = 1";

const ROLES: [SessionRole; 3] = [SessionRole::Query, SessionRole::Meta, SessionRole::Monitor];

fn my_url(test: &str) -> Option<String> {
    match std::env::var("DATARIG_TEST_MYSQL_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            if std::env::var("DATARIG_REQUIRE_MYSQL").is_ok_and(|v| v == "1") {
                panic!("{test}: DATARIG_REQUIRE_MYSQL=1 but DATARIG_TEST_MYSQL_URL is not set");
            }
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set DATARIG_TEST_MYSQL_URL (e.g. mysql://datarig:datarig@127.0.0.1:53306/shop)"
            );
            None
        }
    }
}

/// A profile of driver `driver` for `url`, plain (the proxy keeps sessions plain anyway).
fn profile(url: &str, driver: &str) -> ConnectionConfig {
    ConnectionConfig {
        name: "engines".into(),
        driver: driver.into(),
        dsn: Some(url.to_string()),
        sslmode: "DISABLED".into(),
        ..Default::default()
    }
}

/// What the server is by its own version line, asked on a plain client connection.
struct Server {
    /// The line `VERSION()` answers.
    line: String,
    mariadb: bool,
    version: Version,
}

impl Server {
    async fn of(url: &str) -> Server {
        let opts = mysql_async::Opts::from_url(url).expect("a mysql:// URL");
        let opts = mysql_async::OptsBuilder::from_opts(opts).prefer_socket(false);
        let mut c = mysql_async::Conn::new(opts).await.expect("the side connection opens");
        let line: String = c.query_first("SELECT VERSION()").await.unwrap().expect("a version");
        let _ = c.disconnect().await;
        let version = Version::parse(&line).expect("the version line starts with its number");
        Server { mariadb: line.contains("MariaDB"), line, version }
    }

    fn engine(&self) -> EngineId {
        if self.mariadb { EngineId::MariaDb } else { EngineId::MySql }
    }

    /// The server's greeting as the driver names it (`MySQL 8.4.6`, `MariaDB 11.4.13`).
    fn label(&self) -> String {
        let v = self.version;
        format!("{} {}.{}.{}", if self.mariadb { "MariaDB" } else { "MySQL" }, v.major, v.minor, v.patch)
    }

    /// A greeting naming the other engine, and how the driver names it.
    fn other_greeting(&self) -> (&'static str, &'static str) {
        if self.mariadb { ("8.4.6", "MySQL 8.4.6") } else { ("5.5.5-11.4.13-MariaDB", "MariaDB 11.4.13") }
    }

    /// Greetings naming the other engine (a proxy's), each with a line of its engine that
    /// agrees with it.
    fn other_greetings(&self) -> &'static [(&'static str, &'static str)] {
        if self.mariadb {
            // A MySQL-format greeting, and MariaDB's number with no engine in it.
            &[("8.4.6", "8.4.6"), ("11.4.13", "11.4.13")]
        } else {
            &[("5.5.5-11.4.13-MariaDB", "11.4.13-MariaDB")]
        }
    }

    /// Version lines of the other engine (MariaDB's also in the form of its greeting).
    fn other_lines(&self) -> &'static [&'static str] {
        if self.mariadb { &["8.4.6"] } else { &["11.4.13-MariaDB-ubu2404", "5.5.5-11.4.13-MariaDB"] }
    }

    /// The engine a version line of the other engine names.
    fn other_engine(&self) -> EngineId {
        if self.mariadb { EngineId::MySql } else { EngineId::MariaDb }
    }

    /// Whether the server has session variable `name`: MySQL the newer names of the transaction
    /// settings and `max_execution_time`; MariaDB the older names on every version, the newer
    /// ones from 11.1 on, and `max_statement_time`.
    fn has(&self, name: &str) -> bool {
        match self.mariadb {
            true => {
                TX_NAMES.contains(&name)
                    || name == "max_statement_time"
                    || (TRANSACTION_NAMES.contains(&name) && self.version >= Version::new(11, 1, 0))
            }
            false => TRANSACTION_NAMES.contains(&name) || name == "max_execution_time",
        }
    }

    /// The driver's key of the other engine.
    fn other_key(&self) -> &'static str {
        if self.mariadb { "mysql" } else { "mariadb" }
    }
}

fn unconfirmed(greeting: &str) -> String {
    format!("EngineUnconfirmed {{ greeting: {greeting:?} }}")
}

/// The options of a session of `role`: a query session on a read-only profile with a start-up
/// statement, so a refusal shows it ran none of the session's settings, its read-only check or
/// its start-up statements.
fn options(role: SessionRole, test: &str) -> ConnectOptions {
    let tag = format!("x8{}-{test}", std::process::id());
    let o = ConnectOptions::new(PAGE, role, &tag);
    match role {
        SessionRole::Query => o.read_only(true).session_sql(vec![SessionStatement {
            sql: STARTUP.into(),
            per_transaction: None,
            identity: false,
        }]),
        SessionRole::Meta | SessionRole::Monitor => o,
    }
}

/// A session of `role` on `url`: what it said up to (not with) `Connected`, or why it failed.
async fn open(url: &str, driver: &str, role: SessionRole, test: &str) -> Result<(Session, Vec<DbEvent>), DbError> {
    let (tx, mut rx) = unbounded_channel();
    let session = MyDriver.connect(&profile(url, driver), role, options(role, test), tx);
    let mut before = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Connected) => return Ok((session, before)),
            Some(DbEvent::ConnectFailed { error, .. }) => return Err(error),
            Some(ev) => before.push(ev),
            None => panic!("event channel closed"),
        }
    }
}

async fn ping(url: &str) -> Result<PingInfo, PingError> {
    MyDriver.ping(&profile(url, "mysql"), Duration::from_secs(10), None).await
}

/// The facts a session said first.
fn facts(before: &[DbEvent]) -> Arc<ServerFacts> {
    let Some(DbEvent::Server(facts)) = before.first() else { panic!("the facts first: {before:?}") };
    facts.clone()
}

/// Why a session failed, in debug text; a session that connected fails the test.
fn refused(opened: Result<(Session, Vec<DbEvent>), DbError>, what: &str) -> String {
    match opened {
        Ok((_, before)) => panic!("{what}: connected: {before:?}"),
        Err(error) => format!("{error:?}"),
    }
}

/// Why a test connection failed, in debug text.
fn ping_refused(pinged: Result<PingInfo, PingError>, what: &str) -> String {
    match pinged {
        Ok(info) => panic!("{what}: the test connection succeeded: {info:?}"),
        Err(PingError::Failed(error)) => format!("{error:?}"),
        Err(PingError::Timeout(t)) => panic!("{what}: timed out after {t:?}"),
    }
}

/// One session through its own proxy, and what came of it.
struct Run {
    /// What it said before `Connected` but its facts, in debug text, or why it failed.
    outcome: Result<Vec<String>, String>,
    facts: Option<Arc<ServerFacts>>,
    /// What it said before `Connected`, its facts first; none when it failed.
    before: Vec<DbEvent>,
    /// The proxy's log once it connected or failed.
    log: Vec<String>,
}

/// How the proxy of a [`Run`] is set: the greeting it writes, the version answer it puts in place
/// of the server's (a statement), the results charset it leaves the session with, the session
/// variables it answers for as a server without them ([`Proxy::refuse_names`]).
#[derive(Clone, Copy, Default)]
struct Setup<'a> {
    greeting: Option<&'a str>,
    answer: Option<&'a str>,
    charset: Option<&'a str>,
    refuse: &'a [&'a str],
}

impl Setup<'_> {
    async fn proxy(&self, url: &str) -> Proxy {
        let proxy = Proxy::start(&upstream(url)).await;
        if let Some(c) = self.charset {
            proxy.results_charset(c);
        }
        if let Some(g) = self.greeting {
            proxy.greet_as(g);
        }
        if let Some(a) = self.answer {
            proxy.fault_start(VERSION_START, Fault::Instead(a.into()));
        }
        if !self.refuse.is_empty() {
            proxy.refuse_names(self.refuse);
        }
        proxy
    }

    async fn run(&self, url: &str, role: SessionRole, test: &str) -> Run {
        let proxy = self.proxy(url).await;
        let opened = open(&proxy.url(url), "mysql", role, test).await;
        let log = proxy.queries();
        let (outcome, facts, before) = match opened {
            Ok((_session, before)) => {
                let words = before.iter().filter(|e| !matches!(e, DbEvent::Server(_))).map(|e| format!("{e:?}"));
                (Ok(words.collect()), Some(facts(&before)), before)
            }
            Err(e) => (Err(format!("{e:?}")), None, Vec::new()),
        };
        Run { outcome, facts, before, log }
    }

    async fn ping(&self, url: &str) -> (Result<PingInfo, PingError>, Vec<String>) {
        let proxy = self.proxy(url).await;
        let pinged = ping(&proxy.url(url)).await;
        (pinged, proxy.queries())
    }
}

/// `log` without what the session sends before its settings, and with the session's marker (a
/// random token of each session) left out.
fn legacy(log: &[String]) -> Vec<String> {
    let unmarked = |s: &str| match s.split_once("ATTR_VALUE = '") {
        Some((head, tail)) => format!("{head}ATTR_VALUE = '{}", tail.split_once('\'').map_or("", |(_, rest)| rest)),
        None => s.to_string(),
    };
    log.iter().filter(|s| !OPENING.contains(&s.as_str())).map(|s| unmarked(s)).collect()
}

/// `run` ends as `reference` does (connected with the same words, or failed with the same
/// error), but for the dollar quotes of the language it says: not known, as its two reports
/// disagree on them. It sends the same statements past the version read: all of them on a query
/// session or one that failed, the settings on the others (which go on reading once connected).
fn as_reference_but_dollar_quotes(run: &Run, reference: &Run, what: &str) {
    let not_known = reference.outcome.as_ref().map(|words| {
        words
            .iter()
            .map(|w| {
                w.replace("dollar_quotes: Read", "dollar_quotes: NotKnown")
                    .replace("dollar_quotes: NotRead", "dollar_quotes: NotKnown")
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(run.outcome, not_known.map_err(Clone::clone), "{what}");
    let (got, want) = (legacy(&run.log), legacy(&reference.log));
    if what.contains("Query") || run.outcome.is_err() {
        assert_eq!(got, want, "{what}");
    } else {
        assert_eq!(got.first(), want.first(), "{what}: the settings");
    }
}

/// `run` connected as a session straight to the server, `direct`, does, but for the language
/// it says: the greeting's engine's (`greeting`), with the dollar quotes not known. It sends the
/// same statements past the version read, so its settings are the server's: all of them on a
/// query session, the settings on the others (which go on reading once connected).
fn as_direct_but_the_greetings_language(run: &Run, direct: &Run, greeting: EngineId, what: &str) {
    let dialect = match greeting {
        EngineId::MariaDb => "Sql(MariaDb(",
        EngineId::MySql | EngineId::Postgres | EngineId::Sqlite | EngineId::SqlServer | EngineId::MongoDb => {
            "Sql(MySql("
        }
    };
    let words = direct.outcome.as_ref().unwrap_or_else(|e| panic!("{what}: straight to the server: {e}"));
    let want: Vec<String> = words
        .iter()
        .map(|w| {
            w.replace("Sql(MySql(", dialect)
                .replace("Sql(MariaDb(", dialect)
                .replace("dollar_quotes: Read", "dollar_quotes: NotKnown")
                .replace("dollar_quotes: NotRead", "dollar_quotes: NotKnown")
        })
        .collect();
    assert_eq!(run.outcome, Ok(want), "{what}");
    let (got, want) = (legacy(&run.log), legacy(&direct.log));
    if what.contains("Query") {
        assert_eq!(got, want, "{what}");
    } else {
        assert_eq!(got.first(), want.first(), "{what}: the settings");
    }
}

/// Facts of a session whose greeting names another engine than its version line `line`.
fn assert_engines_disagree(f: &ServerFacts, engine: EngineId, line: &str, what: &str) {
    assert_eq!(f.engine(), engine, "{what}: {f:?}");
    assert_eq!(format!("{:?}", f.topology), "Unknown(EnginesDisagree)", "{what}: {f:?}");
    assert_eq!(format!("{:?}", f.version), "Unknown(EnginesDisagree)", "{what}: {f:?}");
    assert_eq!(f.version_text.as_deref(), Some(line), "{what}: {f:?}");
}

/// The plan format, edits and dollar quotes a greeting of MySQL `v` implies (on MariaDB its JSON
/// plans and its edits).
fn words_of(engine: EngineId, v: Version) -> (Option<ExplainFormat>, Option<EditFormat>, DollarQuotes) {
    match engine {
        EngineId::MySql => (
            (v >= Version::new(8, 0, 16)).then_some(ExplainFormat::MySqlTree),
            (v >= Version::new(8, 0, 17)).then_some(EditFormat::MySql(MySqlEdit { nowait: true })),
            if v >= Version::new(8, 1, 0) { DollarQuotes::Read } else { DollarQuotes::NotRead },
        ),
        EngineId::MariaDb => (Some(ExplainFormat::MariaDbJson), Some(EditFormat::MariaDb), DollarQuotes::NotRead),
        EngineId::Postgres | EngineId::Sqlite | EngineId::SqlServer | EngineId::MongoDb => {
            (None, None, DollarQuotes::NotRead)
        }
    }
}

/// The plan format and edits a session's facts say (`engine::said_words`) and the dollar quotes
/// it said before `Connected`.
fn words(before: &[DbEvent]) -> (Option<ExplainFormat>, Option<EditFormat>, DollarQuotes) {
    let said = before.iter().find_map(|e| if let DbEvent::Server(f) = e { said_words(f) } else { None });
    let (explain, edit) = (said.map(|(explain, _)| explain), said.map(|(_, edit)| edit));
    let dollar = before.iter().find_map(|e| match e {
        DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => Some(m.dollar_quotes),
        _ => None,
    });
    (explain.expect("a plan format"), edit.expect("edits"), dollar.expect("a language"))
}

/// Every session reads the server's version first, before the settings it starts with (and a
/// query session before its start-up statements); a test connection reads only the version.
#[tokio::test(flavor = "multi_thread")]
async fn every_session_reads_the_version_before_its_settings() {
    let test = "every_session_reads_the_version_before_its_settings";
    let Some(url) = my_url(test) else { return };
    Server::of(&url).await;
    for role in ROLES {
        let proxy = Proxy::start(&upstream(&url)).await;
        let opened = open(&proxy.url(&url), "mysql", role, test).await;
        let (_session, _) = opened.unwrap_or_else(|e| panic!("{role:?}: {e:?}"));
        let log = proxy.queries();
        assert_eq!(log.get(..1), Some(&OPENING.map(String::from)[..]), "{role:?}: {log:?}");
        assert!(log.get(1).is_some_and(|s| s.starts_with("SET NAMES ")), "{role:?}: the settings second: {log:?}");
        if role == SessionRole::Query {
            assert!(log.iter().skip(2).any(|s| s == STARTUP), "{role:?}: {log:?}");
        }
    }
    let proxy = Proxy::start(&upstream(&url)).await;
    ping(&proxy.url(&url)).await.expect("test connection");
    assert_eq!(proxy.queries(), [VERSION_SQL]);
}

/// A session that a proxy (or the server's `init_connect`) leaves with a `sql_select_limit` of 0
/// still reads the server's version line: every session connects with the server's engine and
/// that line, and a test connection says it.
#[tokio::test(flavor = "multi_thread")]
async fn a_zero_select_limit_does_not_empty_the_version_answer() {
    let test = "a_zero_select_limit_does_not_empty_the_version_answer";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let proxy = Proxy::start(&upstream(&url)).await;
    proxy.zero_select_limit();
    for role in ROLES {
        let opened = open(&proxy.url(&url), "mysql", role, test).await;
        let (_session, before) = opened.unwrap_or_else(|e| panic!("{role:?}: {e:?}"));
        let f = facts(&before);
        assert_eq!(f.engine(), server.engine(), "{role:?}: {f:?}");
        assert_eq!(f.version_text.as_deref(), Some(server.line.as_str()), "{role:?}: {f:?}");
        assert_eq!(f.version, Fact::Known(server.version), "{role:?}: {f:?}");
    }
    let info = ping(&proxy.url(&url)).await.expect("test connection");
    assert_eq!(info.server_version, server.line);
}

/// A version read that fails keeps its own error: the server's for a statement it refuses, the
/// closed connection's when the connection is closed on it; never one about the engine.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_version_read_keeps_its_own_error() {
    let test = "a_failed_version_read_keeps_its_own_error";
    let Some(url) = my_url(test) else { return };
    Server::of(&url).await;
    let syntax = || Fault::Instead("SELEC VERSION() LIMIT 1".into());
    let is_syntax = |e: &DbError| matches!(e, DbError::Server(_)) && e.raw().starts_with("ERROR 1064 ");
    let is_closed = |e: &DbError| matches!(e, DbError::Closed | DbError::Connection(_));
    for role in ROLES {
        let proxy = Proxy::start(&upstream(&url)).await;
        proxy.fault_start(VERSION_START, syntax());
        let error = open(&proxy.url(&url), "mysql", role, test).await.err();
        assert!(error.as_ref().is_some_and(is_syntax), "{role:?}: {error:?}");
        assert_eq!(proxy.queries(), OPENING, "{role:?}");
        let proxy = Proxy::start(&upstream(&url)).await;
        proxy.fault_start(VERSION_START, Fault::Close);
        let error = open(&proxy.url(&url), "mysql", role, test).await.err();
        assert!(error.as_ref().is_some_and(is_closed), "{role:?}: {error:?}");
        assert_eq!(proxy.queries(), OPENING, "{role:?}");
    }
    let proxy = Proxy::start(&upstream(&url)).await;
    proxy.fault_start(VERSION_START, syntax());
    match ping(&proxy.url(&url)).await {
        Err(PingError::Failed(e)) => assert!(is_syntax(&e), "ping: {e:?}"),
        other => panic!("ping: {other:?}"),
    }
    let proxy = Proxy::start(&upstream(&url)).await;
    proxy.fault_start(VERSION_START, Fault::Close);
    match ping(&proxy.url(&url)).await {
        Err(PingError::Failed(e)) => assert!(is_closed(&e), "ping: {e:?}"),
        other => panic!("ping: {other:?}"),
    }
}

/// A version answer of no row, `NULL` or bytes that are not UTF-8 text confirms no engine: every
/// session is refused after the read, and a test connection fails the same way.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_or_null_version_answer_is_unconfirmed() {
    let test = "an_empty_or_null_version_answer_is_unconfirmed";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    for answer in ["SELECT 1 FROM DUAL WHERE FALSE", "SELECT NULL", "SELECT X'FF'"] {
        for role in ROLES {
            let proxy = Proxy::start(&upstream(&url)).await;
            proxy.fault_start(VERSION_START, Fault::Instead(answer.into()));
            let error = refused(open(&proxy.url(&url), "mysql", role, test).await, answer);
            assert_eq!(error, unconfirmed(&server.label()), "{answer} {role:?}");
            assert_eq!(proxy.queries(), OPENING, "{answer} {role:?}");
        }
        let proxy = Proxy::start(&upstream(&url)).await;
        proxy.fault_start(VERSION_START, Fault::Instead(answer.into()));
        let error = ping_refused(ping(&proxy.url(&url)).await, answer);
        assert_eq!(error, unconfirmed(&server.label()), "{answer}: ping");
    }
}

/// A session that a proxy (or the server's `init_connect`) leaves sending its results in a
/// character set that is not ASCII-compatible (`utf16`, `utf32`) gets even the column
/// definitions of an answer converted, which the client cannot read: the version read fails
/// with its own connection error and nothing else is sent, on every session and in a test
/// connection. Such a session never read an answer before the version read either (see
/// [`a_non_utf8_results_charset_leaves_no_answer_readable`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_results_charset_fails_the_version_read_with_its_own_error() {
    let test = "a_non_utf8_results_charset_fails_the_version_read_with_its_own_error";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (other, _) = server.other_greeting();
    for charset in ["utf16", "utf32"] {
        for greeting in [None, Some(other)] {
            let setup = Setup { charset: Some(charset), greeting, ..Setup::default() };
            for role in ROLES {
                let what = format!("{charset} {greeting:?} {role:?}");
                let run = setup.run(&url, role, test).await;
                let error = run.outcome.err().unwrap_or_else(|| panic!("{what}: connected"));
                assert!(error.starts_with("Connection(") && error.contains("InvalidData"), "{what}: {error}");
                assert_eq!(run.log, [VERSION_SQL], "{what}");
            }
            let (pinged, log) = setup.ping(&url).await;
            let error = ping_refused(pinged, charset);
            assert!(error.starts_with("Connection(") && error.contains("InvalidData"), "{charset}: ping: {error}");
            assert_eq!(log, [VERSION_SQL], "{charset}: ping");
        }
    }
}

/// What the session's settings statement keeps of the results character set it starts with
/// (each value is set back to itself): under `utf16` or `utf32` no answer can be read on that
/// connection at all, with this client, whatever is asked; so sessions there never worked, and
/// the version read only fails first.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_results_charset_leaves_no_answer_readable() {
    let test = "a_non_utf8_results_charset_leaves_no_answer_readable";
    let Some(url) = my_url(test) else { return };
    Server::of(&url).await;
    for charset in ["utf16", "utf32"] {
        let proxy = Setup { charset: Some(charset), ..Setup::default() }.proxy(&url).await;
        let opts = mysql_async::Opts::from_url(&proxy.url(&url)).expect("a mysql:// URL");
        // Known settings, so the client reads no answer of its own while it connects (as the
        // driver's sessions do not).
        let opts = mysql_async::OptsBuilder::from_opts(opts)
            .prefer_socket(false)
            .max_allowed_packet(Some(64 * 1024 * 1024))
            .wait_timeout(Some(28800));
        let mut c = mysql_async::Conn::new(opts).await.expect("the connection opens");
        let settings = "SET NAMES utf8mb4, SESSION character_set_results = @@SESSION.character_set_results";
        c.query_drop(settings).await.expect("the settings statement");
        let read: Result<Option<String>, _> = c.query_first("SELECT 1").await;
        let error = format!("{:?}", read.expect_err("no answer is readable"));
        assert!(error.contains("InvalidData") || error.contains("catalog"), "{charset}: {error}");
        let _ = c.disconnect().await;
    }
}

/// What the proxy sets, the values charset the session says, its `character_set_results` and
/// `character_set_connection`, and the text of `t` and `h`.
type Case = (&'static str, &'static str, [Option<&'static str>; 2], [&'static str; 2]);

/// A results or connection character set a proxy (or `init_connect`) leaves on the session is
/// kept by its settings, as it always was: the session reads its answers in it. The values and
/// bytes are the ones the session read before the version read was added (the same on MySQL 8.4
/// and MariaDB 11.4).
#[tokio::test(flavor = "multi_thread")]
async fn a_latin1_or_null_results_charset_stays_as_it_was() {
    let test = "a_latin1_or_null_results_charset_stays_as_it_was";
    let Some(url) = my_url(test) else { return };
    Server::of(&url).await;
    let cafe = "SELECT 'caf\u{e9}' AS t, HEX('caf\u{e9}') AS h";
    let vars = "SELECT @@SESSION.character_set_results, @@SESSION.character_set_connection";
    let cases: [Case; 3] = [
        ("latin1", "latin1", [Some("latin1"), Some("utf8mb4")], ["0x636166E9", "636166C3A9"]),
        ("NULL", "binary", [None, Some("utf8mb4")], ["caf\u{e9}", "636166C3A9"]),
        (
            "latin1, character_set_connection = latin1",
            "latin1",
            [Some("latin1"), Some("latin1")],
            ["0x636166E9", "636166E9"],
        ),
    ];
    for (setting, values, variables, bytes) in cases {
        let proxy = Setup { charset: Some(setting), ..Setup::default() }.proxy(&url).await;
        let mut c = Query::open(&proxy.url(&url), test).await;
        let said = c.values.clone().unwrap_or_else(|| panic!("{setting}: no values said"));
        assert!(said.contains(&format!("charset: {values:?}")), "{setting}: {said}");
        assert_eq!(c.rows(1, vars).await, [variables.map(|v| v.map(String::from))], "{setting}");
        assert_eq!(c.rows(2, cafe).await, [bytes.map(|b| Some(b.to_string()))], "{setting}");
    }
}

/// A query session to run statements on, and what it said of its values first.
struct Query {
    session: Session,
    rx: tokio::sync::mpsc::UnboundedReceiver<DbEvent>,
    values: Option<String>,
}

impl Query {
    async fn open(url: &str, test: &str) -> Query {
        let (tx, mut rx) = unbounded_channel();
        let role = SessionRole::Query;
        let session = MyDriver.connect(&profile(url, "mysql"), role, ConnectOptions::new(PAGE, role, test), tx);
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
                Some(DbEvent::Connected) => break,
                Some(DbEvent::ConnectFailed { error, .. }) => panic!("connect failed: {error:?}"),
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
        let mut q = Query { session, rx, values: None };
        if let Some(DbEvent::SessionValues(v)) = q.next().await {
            q.values = Some(format!("{v:?}"));
        }
        q
    }

    async fn next(&mut self) -> Option<DbEvent> {
        tokio::time::timeout(Duration::from_secs(15), self.rx.recv()).await.expect("an event")
    }

    /// The rows of `sql`, run as run `id`.
    async fn rows(&mut self, id: u64, sql: &str) -> Vec<Vec<Option<String>>> {
        self.session.send(DbCommand::Execute {
            max_rows: None,
            id,
            statements: vec![sql.to_string()],
            paging: PagingMode::NoHold,
            tx: TxRule::Auto,
        });
        loop {
            match self.next().await {
                Some(DbEvent::Page { id: i, columns: Some(_), rows, .. }) if i == id => return rows,
                Some(ev @ (DbEvent::Failed { .. } | DbEvent::Lost { .. })) => panic!("{sql}: {ev:?}"),
                Some(_) => {}
                None => panic!("{sql}: event channel closed"),
            }
        }
    }
}

/// A version line with no number in it leaves the version unknown and the session connects:
/// `1` (what the text protocol sends for `SELECT 1`) under a MySQL greeting, a line that names
/// MariaDB and no number under MariaDB's. Its words are the greeting's. Under MariaDB's greeting
/// `1` names MySQL, so the query session names its transaction settings as MySQL does: from 11.1
/// on MariaDB has those names too and the session connects with the engines disagreeing; before
/// 11.1 the server refuses them.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_answer_without_a_number_connects_with_the_version_unknown() {
    let test = "a_version_answer_without_a_number_connects_with_the_version_unknown";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (answer, line) = if server.mariadb { ("SELECT 'x-MariaDB'", "x-MariaDB") } else { ("SELECT 1", "1") };
    for role in ROLES {
        let proxy = Proxy::start(&upstream(&url)).await;
        proxy.fault_start(VERSION_START, Fault::Instead(answer.into()));
        let opened = open(&proxy.url(&url), "mysql", role, test).await;
        let (_session, before) = opened.unwrap_or_else(|e| panic!("{role:?}: {e:?}"));
        assert!(!proxy.fault_pending(), "{role:?}: the version was read");
        let f = facts(&before);
        assert_eq!(f.engine(), server.engine(), "{role:?}: {f:?}");
        assert_eq!(f.version, Fact::Unknown(Why::VersionUnknown), "{role:?}: {f:?}");
        assert_eq!(f.version_text.as_deref(), Some(line), "{role:?}: {f:?}");
        assert_eq!(words(&before), words_of(server.engine(), server.version), "{role:?}");
    }
    if server.mariadb {
        let run = Setup { answer: Some("SELECT 1"), ..Setup::default() }.run(&url, SessionRole::Query, test).await;
        assert_eq!(names_sent(&run.log, "1 on MariaDB"), TRANSACTION_NAMES);
        if server.has("transaction_isolation") {
            let f = run.facts.unwrap_or_else(|| panic!("1 on MariaDB: {:?}", run.outcome));
            assert_engines_disagree(&f, EngineId::MySql, "1", "1 on MariaDB");
        } else {
            assert_eq!(run.outcome, Err(unknown_variable("transaction_isolation")), "1 on MariaDB");
        }
    }
}

/// A blank version line (empty or only spaces) confirms no engine, whatever the greeting names:
/// every session is refused after the read and runs nothing else, a test connection fails, and
/// none of them goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_blank_version_answer_is_unconfirmed_whatever_the_greeting() {
    let test = "a_blank_version_answer_is_unconfirmed_whatever_the_greeting";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (other, other_label) = server.other_greeting();
    let own_label = server.label();
    for answer in ["SELECT ''", "SELECT '  '"] {
        for (greeting, label) in [(None, own_label.as_str()), (Some(other), other_label)] {
            let start = || async {
                let proxy = Proxy::start(&upstream(&url)).await;
                if let Some(g) = greeting {
                    proxy.greet_as(g);
                }
                proxy.fault_start(VERSION_START, Fault::Instead(answer.into()));
                proxy
            };
            for role in ROLES {
                let proxy = start().await;
                let error = refused(open(&proxy.url(&url), "mysql", role, test).await, answer);
                assert_eq!(error, unconfirmed(label), "{answer} {greeting:?} {role:?}");
                assert_eq!(proxy.queries(), OPENING, "{answer} {greeting:?} {role:?}");
            }
            let proxy = start().await;
            let error = ping_refused(ping(&proxy.url(&url)).await, answer);
            assert_eq!(error, unconfirmed(label), "{answer} {greeting:?}: ping");
        }
    }
}

/// A greeting naming the other engine (a proxy's: MySQL's format in front of MariaDB, MariaDB's
/// in front of MySQL) is not refused: every session connects, says what the greeting implies
/// (its plan format and edits, and the dialect its text is read in) and sets itself up as a
/// session straight to the server does, its settings named as the server has them: behind a
/// proxy the greeting is the proxy's, and the server is what runs the statements. Its facts name
/// the line's engine, with the version and how it reaches the server unknown. A test connection
/// succeeds and names the line's engine. A MariaDB greeting without `5.5.5-` still names
/// MariaDB. The dollar quotes the session says are not known: every greeting here gives the
/// other answer than the server's line (MariaDB's greeting none, MySQL 8.4's line reads them; a
/// MySQL-format greeting of 8.4.6 or 11.4.13 reads them, MariaDB's line none).
#[tokio::test(flavor = "multi_thread")]
async fn a_greeting_naming_the_other_engine_connects_with_the_servers_settings() {
    let test = "a_greeting_naming_the_other_engine_connects_with_the_servers_settings";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    for &(greeting, agreeing) in server.other_greetings() {
        let subject = Setup { greeting: Some(greeting), ..Setup::default() };
        // What the greeting implies: the engine and number of a line that agrees with it.
        let greeted = Version::parse(agreeing).expect("a number");
        let (explain, edit, _) = words_of(server.other_engine(), greeted);
        for role in ROLES {
            let what = format!("{greeting} {role:?}");
            let run = subject.run(&url, role, test).await;
            let direct = Setup::default().run(&url, role, test).await;
            as_direct_but_the_greetings_language(&run, &direct, server.other_engine(), &what);
            assert_eq!(run.log.get(..1), Some(&OPENING.map(String::from)[..]), "{what}");
            let f = run.facts.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", run.outcome));
            assert_engines_disagree(f, server.engine(), &server.line, &what);
            assert_eq!(words(&run.before), (explain, edit, DollarQuotes::NotKnown), "{what}");
        }
        let (pinged, log) = subject.ping(&url).await;
        let info = pinged.unwrap_or_else(|e| panic!("{greeting}: ping: {e:?}"));
        assert_eq!(info.server_version, server.line, "{greeting}: ping");
        assert_eq!(info.identity.engine, Fact::Known(server.engine()), "{greeting}: ping");
        assert_eq!(format!("{:?}", info.identity.version), "Unknown(EnginesDisagree)", "{greeting}: ping");
        assert_eq!(log, [VERSION_SQL], "{greeting}: ping");
    }
    if server.mariadb {
        let run = Setup { greeting: Some("11.4.13-MariaDB"), ..Setup::default() };
        let run = run.run(&url, SessionRole::Query, test).await;
        let f = run.facts.unwrap_or_else(|| panic!("no 5.5.5-: {:?}", run.outcome));
        assert_eq!(f.engine(), EngineId::MariaDb, "{f:?}");
        assert_eq!(f.topology, Fact::Known(Topology::Direct), "{f:?}");
    }
}

/// A version line naming the other engine under the server's own greeting (a proxy that answers
/// `VERSION()` itself) is followed: its facts name the line's engine with the version and how it
/// reaches the server unknown, a test connection names the line's engine, and every session
/// names its settings as the line says ([`line_names`]). Where the server has those names, the
/// session ends and sends what it does without the proxy changing the answer (the dollar quotes
/// it says are not known: the server's greeting and the other engine's line give opposite
/// answers, MySQL 8.4 reads them, MariaDB does not); where it lacks one, the server refuses the
/// settings (`ERROR 1193`, unknown system variable) and the session does not open.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewritten_version_answer_follows_the_line() {
    let test = "a_rewritten_version_answer_follows_the_line";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    for &line in server.other_lines() {
        let answer = format!("SELECT '{line}'");
        let subject = Setup { answer: Some(&answer), ..Setup::default() };
        let (names, limit) = line_names(line);
        for role in ROLES {
            let what = format!("{line} {role:?}");
            let run = subject.run(&url, role, test).await;
            assert_eq!(names_sent(&run.log, &what), names, "{what}");
            let limited = (role != SessionRole::Query).then_some(limit);
            let lacking: Vec<&str> = names.into_iter().chain(limited).filter(|n| !server.has(n)).collect();
            if lacking.is_empty() {
                as_reference_but_dollar_quotes(&run, &Setup::default().run(&url, role, test).await, &what);
                let f = run.facts.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", run.outcome));
                assert_engines_disagree(f, server.other_engine(), line, &what);
                continue;
            }
            let refused = |n: &&str| run.outcome == Err(unknown_variable(n));
            assert!(lacking.iter().any(refused), "{what}: {:?}, lacking {lacking:?}", run.outcome);
        }
        let (pinged, log) = subject.ping(&url).await;
        let info = pinged.unwrap_or_else(|e| panic!("{line}: ping: {e:?}"));
        assert_eq!(info.server_version, line, "{line}: ping");
        assert_eq!(info.identity.engine, Fact::Known(server.other_engine()), "{line}: ping");
        assert_eq!(format!("{:?}", info.identity.version), "Unknown(EnginesDisagree)", "{line}: ping");
        assert_eq!(log, [VERSION_SQL], "{line}: ping");
    }
}

/// The profile's key never decides the engine: a profile naming the sibling engine (`mariadb`
/// on MySQL, `mysql` on MariaDB) connects, and its facts name the server's engine.
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_key_naming_the_sibling_connects() {
    let test = "a_profile_key_naming_the_sibling_connects";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    for role in ROLES {
        let opened = open(&url, server.other_key(), role, test).await;
        let (_session, before) = opened.unwrap_or_else(|e| panic!("{role:?}: {e:?}"));
        assert_eq!(facts(&before).engine(), server.engine(), "{role:?}");
    }
}

/// A greeting naming another version of the same engine leaves the version unknown (the reports
/// disagree) and the session connects; what it says before `Connected` is what the greeting
/// implies, as before, but for the dollar quotes when the two numbers lie on either side of
/// MySQL 8.1.0 (a greeting of 8.0.40 in front of 8.4): those are not known.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_number_the_reports_disagree_on_is_unknown_and_changes_no_word() {
    let test = "a_version_number_the_reports_disagree_on_is_unknown_and_changes_no_word";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (greeting, greeted) = if server.mariadb {
        ("5.5.5-10.11.9-MariaDB", Version::new(10, 11, 9))
    } else {
        ("8.0.40", Version::new(8, 0, 40))
    };
    for role in ROLES {
        let proxy = Proxy::start(&upstream(&url)).await;
        proxy.greet_as(greeting);
        let opened = open(&proxy.url(&url), "mysql", role, test).await;
        let (_session, before) = opened.unwrap_or_else(|e| panic!("{role:?}: {e:?}"));
        let f = facts(&before);
        assert_eq!(f.engine(), server.engine(), "{role:?}: {f:?}");
        assert_eq!(format!("{:?}", f.version), "Unknown(VersionsDisagree)", "{role:?}: {f:?}");
        assert_eq!(f.version_text.as_deref(), Some(server.line.as_str()), "{role:?}: {f:?}");
        let (explain, edit, by_greeting) = words_of(server.engine(), greeted);
        let (_, _, by_line) = words_of(server.engine(), server.version);
        let dollar_quotes = if by_line == by_greeting { by_greeting } else { DollarQuotes::NotKnown };
        assert_eq!(words(&before), (explain, edit, dollar_quotes), "{role:?}");
    }
}

/// A new session of a profile (as the app opens on a reconnect) reads the version again: once
/// the greeting names the other engine, the next session's facts say the engines disagree.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_reads_the_version_again() {
    let test = "a_reconnect_reads_the_version_again";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let proxy = Proxy::start(&upstream(&url)).await;
    let (session, before) = open(&proxy.url(&url), "mysql", SessionRole::Query, test).await.expect("first session");
    assert_eq!(proxy.queries().get(..1), Some(&OPENING.map(String::from)[..]));
    assert_eq!(facts(&before).topology, Fact::Known(Topology::Direct));
    drop(session);
    let (greeting, _) = server.other_greeting();
    proxy.greet_as(greeting);
    let sent = proxy.queries().len();
    let opened = open(&proxy.url(&url), "mysql", SessionRole::Query, test).await;
    assert_eq!(proxy.queries().get(sent..sent + 1), Some(&OPENING.map(String::from)[..]));
    if let Ok((_, before)) = &opened {
        assert_engines_disagree(&facts(before), server.engine(), &server.line, "reconnect");
    }
}

// ── A session whose reports name two engines is judged on both ──────────────────────────────

/// A query session through a proxy that greets as the other engine, with its events.
struct TwoEngines {
    proxy: Proxy,
    session: Session,
    rx: tokio::sync::mpsc::UnboundedReceiver<DbEvent>,
}

impl TwoEngines {
    /// A query session on `url` behind a greeting of the other engine: read-only with the
    /// tests' start-up statement when `read_only`, else with start-up statements `startup`.
    async fn open(url: &str, test: &str, read_only: bool, startup: &[&str]) -> TwoEngines {
        let server = Server::of(url).await;
        let setup = Setup { greeting: Some(server.other_greeting().0), ..Setup::default() };
        let (s, f) = TwoEngines::behind(&setup, url, test, read_only, startup).await;
        assert_engines_disagree(&f, server.engine(), &server.line, test);
        s
    }

    /// [`TwoEngines::open`] through a proxy set as `setup`, with the facts the session said.
    async fn behind(
        setup: &Setup<'_>,
        url: &str,
        test: &str,
        read_only: bool,
        startup: &[&str],
    ) -> (TwoEngines, Arc<ServerFacts>) {
        let proxy = setup.proxy(url).await;
        let (tx, mut rx) = unbounded_channel();
        let tag = format!("x13{}-{test}", std::process::id());
        let o = match read_only {
            true => options(SessionRole::Query, test),
            false => ConnectOptions::new(PAGE, SessionRole::Query, &tag).session_sql(
                startup
                    .iter()
                    .map(|s| SessionStatement { sql: s.to_string(), per_transaction: None, identity: false })
                    .collect(),
            ),
        };
        let session = MyDriver.connect(&profile(&proxy.url(url), "mysql"), SessionRole::Query, o, tx);
        let mut before = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
                Some(DbEvent::Connected) => break,
                Some(DbEvent::ConnectFailed { error, .. }) => panic!("{test}: connect failed: {error:?}"),
                Some(ev) => before.push(ev),
                None => panic!("event channel closed"),
            }
        }
        (TwoEngines { proxy, session, rx }, facts(&before))
    }

    /// The answer to command `cmd` (number `id`): its error, or the answer in debug text.
    async fn ask(&mut self, id: u64, cmd: DbCommand) -> Result<String, DbError> {
        self.session.send(cmd);
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(60), self.rx.recv())
                .await
                .expect("an event")
                .expect("the session goes on");
            let result = match &ev {
                DbEvent::Failed { id: i, error, .. } if *i == id => Err(error.clone()),
                DbEvent::Page { id: i, columns: Some(_), .. } | DbEvent::Done { id: i, .. } if *i == id => {
                    Ok(format!("{ev:?}"))
                }
                DbEvent::Counted { id: i, result, .. } if *i == id => result.clone().map(|n| n.to_string()),
                DbEvent::GroupCounted { id: i, result, .. } if *i == id => {
                    result.as_ref().map(|g| format!("{} values", g.values.len())).map_err(Clone::clone)
                }
                DbEvent::RepeatChecked { id: i, result } if *i == id => result.clone().map(|()| "repeatable".into()),
                DbEvent::Exported { id: i, result, .. } if *i == id => {
                    result.as_ref().map(|_| "exported".to_string()).map_err(Clone::clone)
                }
                _ => continue,
            };
            return result;
        }
    }

    /// [`TwoEngines::ask`] for `cmd` judged on both engines' rules, as the app judges a
    /// command once the session said its reports name two engines.
    async fn ask_both(&mut self, id: u64, cmd: DbCommand) -> Result<String, DbError> {
        let judged = datarig_core::sql::risk::mysql::Judged::WithSibling;
        self.ask(id, DbCommand::Judged { judged, dialect: None, command: Box::new(cmd) }).await
    }

    fn execute(id: u64, sql: &str) -> DbCommand {
        DbCommand::Execute {
            id,
            statements: vec![sql.to_string()],
            paging: PagingMode::NoHold,
            tx: TxRule::Auto,
            max_rows: None,
        }
    }

    fn count(id: u64, sql: &str) -> DbCommand {
        DbCommand::Count { id, sql: sql.into(), limit: None }
    }
}

/// A session whose greeting names the other engine is judged on both engines' rules: on a
/// read-only profile the driver's re-run allowlist refuses what either engine refuses, whatever
/// command asks (`CheckRepeat`, a `Resume` of a later page and a `Count`, which ask the server
/// about the names first), and sends nothing of it. On the MariaDB server behind a MySQL 8.4.6
/// greeting `BIN_TO_UUID` (no built-in of MariaDB's, which MySQL's rules allow); on the MySQL
/// server behind a MariaDB 11.4.13 greeting a quoted `DATABASE` (which only MariaDB reads as
/// the built-in). A plain read runs and is asked about as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_session_is_judged_on_both_engines() {
    let test = "a_disagreeing_session_is_judged_on_both_engines";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let sql = if server.mariadb {
        "SELECT BIN_TO_UUID(UNHEX('00112233445566778899AABBCCDDEEFF')) AS u"
    } else {
        "SELECT `DATABASE`() AS d"
    };
    let mut s = TwoEngines::open(&url, test, true, &[]).await;
    let resume = |id| DbCommand::Resume { id, sql: sql.into(), skip: 1, paging: PagingMode::NoHold, max_rows: None };
    let commands = [
        ("CheckRepeat", 1, DbCommand::CheckRepeat { id: 1, sql: sql.into() }),
        ("Resume", 2, resume(2)),
        ("Count", 3, TwoEngines::count(3, sql)),
    ];
    for (what, id, cmd) in commands {
        let from = s.proxy.queries().len();
        let got = s.ask_both(id, cmd).await;
        let sent = s.proxy.queries()[from..].to_vec();
        assert!(
            matches!(got, Err(DbError::NotRepeatable(NotRepeatable::UserFunction))),
            "{what}: {got:?}, sent {sent:?}"
        );
        assert!(sent.is_empty(), "{what}: nothing sent: {sent:?}");
    }
    let plain = "SELECT 1 AS a";
    let got = s.ask_both(10, TwoEngines::execute(10, plain)).await;
    assert!(got.as_deref().is_ok_and(|ev| ev.starts_with("Page")), "{got:?}");
    let from = s.proxy.queries().len();
    let got = s.ask_both(11, DbCommand::CheckRepeat { id: 11, sql: plain.into() }).await;
    assert!(!matches!(got, Err(DbError::NotRepeatable(_))), "{got:?}");
    assert!(s.proxy.queries().len() > from, "the server was asked, as before: {got:?}");
}

/// MariaDB's own executable comments (`/*M! … */`) on a session whose greeting names the other
/// engine: either engine may be the one that runs the text, so text the user wrote holding one
/// (a run, a check before a statement runs again) is refused
/// before anything of it is sent, whichever server is behind the greeting. A `/*! … */` comment
/// goes on as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_session_sends_no_mariadb_only_comment() {
    let test = "a_disagreeing_session_sends_no_mariadb_only_comment";
    let Some(url) = my_url(test) else { return };
    let mut s = TwoEngines::open(&url, test, false, &[]).await;
    let sql = "SELECT 1 /*M! , 2 */";
    let check = DbCommand::CheckRepeat { id: 2, sql: sql.into() };
    for (what, id, cmd) in [("Execute", 1, TwoEngines::execute(1, sql)), ("CheckRepeat", 2, check)] {
        let from = s.proxy.queries().len();
        let got = s.ask_both(id, cmd).await;
        let sent = s.proxy.queries()[from..].to_vec();
        assert_eq!(got, Err(DbError::CommentUnsupported), "{what}: sent {sent:?}");
        assert!(sent.is_empty(), "{what}: nothing sent: {sent:?}");
    }
    let got = s.ask_both(3, TwoEngines::execute(3, "SELECT 1 /*! , 2 */")).await;
    assert!(got.as_deref().is_ok_and(|ev| ev.starts_with("Page")), "{got:?}");
}

/// The next transaction's settings on a session whose greeting names the other engine: a
/// statement counts as setting them when either engine's reading says so, the stronger answer
/// winning. An executable comment for MySQL 8 (`/*!80000 … */`, which MariaDB reads as a
/// comment) may set them: after it, whether it succeeded or failed, a count waits for a
/// transaction to start or end (`NextTransactionSet`); a `COMMIT` clears that. A plain `SET
/// TRANSACTION` sets them only once it succeeded. A start-up statement counts the same way. On
/// the MariaDB server (behind a MySQL greeting) MySQL's reading counted it before too; on the
/// MySQL server (behind a MariaDB greeting) MariaDB's reading alone counted it as nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_transaction_state_after_success_and_after_failure() {
    let test = "the_next_transaction_state_after_success_and_after_failure";
    let Some(url) = my_url(test) else { return };
    let mut s = TwoEngines::open(&url, test, false, &[]).await;
    let waits = |got: &Result<String, DbError>| matches!(got, Err(DbError::NextTransactionSet));
    let mut id = 0;
    let mut step = |sql: &'static str| {
        id += 2;
        (id, sql)
    };
    let steps: [(&str, Option<bool>, bool); 6] = [
        // (statement, whether it succeeds where known, whether a count then waits)
        ("/*!80000 SET TRANSACTION READ ONLY */", None, true),
        ("COMMIT", Some(true), false),
        // MySQL refuses the level; MariaDB reads only a comment, which it answers with OK.
        ("/*!80000 SET TRANSACTION ISOLATION LEVEL NO_SUCH_LEVEL */", None, true),
        ("COMMIT", Some(true), false),
        ("SET TRANSACTION ISOLATION LEVEL NO_SUCH_LEVEL", Some(false), false),
        ("SET TRANSACTION READ ONLY", Some(true), true),
    ];
    for (sql, succeeds, then_waits) in steps {
        let (n, sql) = step(sql);
        let ran = s.ask_both(n, TwoEngines::execute(n, sql)).await;
        if let Some(ok) = succeeds {
            assert_eq!(ran.is_ok(), ok, "{sql}: {ran:?}");
        }
        let got = s.ask_both(n + 1, TwoEngines::count(n + 1, "SELECT 1 AS a")).await;
        assert_eq!(waits(&got), then_waits, "after {sql} ({ran:?}): {got:?}");
    }
    // A start-up statement counts the same way.
    let mut s = TwoEngines::open(&url, test, false, &["/*!80000 SET TRANSACTION READ ONLY */"]).await;
    let got = s.ask_both(1, TwoEngines::count(1, "SELECT 1 AS a")).await;
    assert!(waits(&got), "after the start-up statement: {got:?}");
}

/// Whether `got` is the refusal of a command judged on fewer engines than the session's
/// server's reports name (its rules changed after it was judged: run it again).
fn judged_on_fewer(got: &Result<String, DbError>) -> bool {
    got.as_ref().is_err_and(|e| format!("{e:?}") == "ReportsChanged")
}

/// A command judged before the session said its server's reports name two engines (judged on
/// one engine's rules, as every command the app judged before such facts) reaches no server
/// whose session found two engines: `Execute`, `Resume`, `Count` and `Export` are refused with
/// the reason that the server's reports changed, and nothing of them is sent. The user runs it
/// again, judged anew.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_judged_on_fewer_engines_than_the_session_is_not_sent() {
    let test = "a_command_judged_on_fewer_engines_than_the_session_is_not_sent";
    let Some(url) = my_url(test) else { return };
    let mut s = TwoEngines::open(&url, test, false, &[]).await;
    let (sink, _keep) = tokio::sync::mpsc::channel(4);
    let commands = [
        ("Execute", 1, TwoEngines::execute(1, "DO BIN_TO_UUID(UNHEX('00112233445566778899AABBCCDDEEFF'))")),
        (
            "Resume",
            2,
            DbCommand::Resume {
                id: 2,
                sql: "SELECT 1 AS a".into(),
                skip: 0,
                paging: PagingMode::NoHold,
                max_rows: None,
            },
        ),
        ("Count", 3, TwoEngines::count(3, "SELECT 1 AS a")),
        (
            "Export",
            4,
            DbCommand::Export {
                id: 4,
                sql: "SELECT 1 AS a".into(),
                guard: datarig_core::driver::ExportGuard::Confirmed,
                sink,
                batch: 10,
            },
        ),
    ];
    let mut through = Vec::new();
    for (what, id, cmd) in commands {
        let from = s.proxy.queries().len();
        let got = s.ask(id, cmd).await;
        let sent = s.proxy.queries()[from..].to_vec();
        if !judged_on_fewer(&got) || !sent.is_empty() {
            through.push(format!("{what}: {got:?}, sent {sent:?}"));
        }
    }
    assert!(through.is_empty(), "{} got through:\n{}", through.len(), through.join("\n"));
}

/// A session whose reports name one engine is unchanged: a command judged on that engine's
/// rules is sent and answered as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_on_an_agreeing_session_is_sent_as_before() {
    let test = "a_command_on_an_agreeing_session_is_sent_as_before";
    let Some(url) = my_url(test) else { return };
    let proxy = Proxy::start(&upstream(&url)).await;
    let (tx, mut rx) = unbounded_channel();
    let o = ConnectOptions::new(PAGE, SessionRole::Query, &format!("x13{}-{test}", std::process::id()));
    let session = MyDriver.connect(&profile(&proxy.url(&url), "mysql"), SessionRole::Query, o, tx);
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Connected) => break,
            Some(DbEvent::ConnectFailed { error, .. }) => panic!("connect failed: {error:?}"),
            Some(_) => {}
            None => panic!("event channel closed"),
        }
    }
    let mut s = TwoEngines { proxy, session, rx };
    let got = s.ask(1, TwoEngines::execute(1, "SELECT 1 AS a")).await;
    assert!(got.as_deref().is_ok_and(|ev| ev.starts_with("Page")), "{got:?}");
    assert!(s.proxy.queries().iter().any(|q| q == "SELECT 1 AS a"), "sent");
    let got = s.ask(2, TwoEngines::count(2, "SELECT 1 AS a")).await;
    assert!(!judged_on_fewer(&got), "{got:?}");
}

// ── The names of the session's transaction settings ────────────────────────────────────────

/// The older names of the transaction settings, which MariaDB has on every version the driver
/// serves.
const TX_NAMES: [&str; 2] = ["tx_read_only", "tx_isolation"];

/// The names MySQL has on every version and MariaDB from 11.1 on.
const TRANSACTION_NAMES: [&str; 2] = ["transaction_read_only", "transaction_isolation"];

/// Which names of the transaction settings `log` sends: the older ones (`tx_*`) or the newer
/// ones (`transaction_*`). A log that sends both, or neither, fails the test.
fn names_sent(log: &[String], what: &str) -> [&'static str; 2] {
    let sends = |names: [&str; 2]| log.iter().any(|q| names.iter().any(|n| q.contains(n)));
    match (sends(TX_NAMES), sends(TRANSACTION_NAMES)) {
        (true, false) => TX_NAMES,
        (false, true) => TRANSACTION_NAMES,
        (tx, transaction) => panic!("{what}: tx_* sent {tx}, transaction_* sent {transaction}: {log:?}"),
    }
}

/// The names of the transaction settings, and the statement time limit, a session whose
/// greeting names another engine than its version line `line` takes: those of the line's engine,
/// at the number the line starts with (MariaDB's older names before 11.1, or with no number).
fn line_names(line: &str) -> ([&'static str; 2], &'static str) {
    match line.contains("MariaDB") {
        true => {
            let newer = Version::parse(line).is_some_and(|v| v >= Version::new(11, 1, 0));
            (if newer { TRANSACTION_NAMES } else { TX_NAMES }, "max_statement_time")
        }
        false => (TRANSACTION_NAMES, "max_execution_time"),
    }
}

/// How a session fails whose server lacks session variable `name`, in debug text.
fn unknown_variable(name: &str) -> String {
    format!("Server(\"ERROR 1193 (HY000): Unknown system variable '{name}'\")")
}

/// A session that connected without a word on its read-only: the server reported it, so it
/// was never asked ([`ask_read_only`] and the question for what was not reported are not in the
/// log), and nothing said it was not kept.
fn read_only_reported(run: &Run, what: &str) {
    let words = run.outcome.as_ref().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(!words.iter().any(|w| w.contains("ReadOnlyUnconfirmed")), "{what}: {words:?}");
    let asked = run
        .log
        .iter()
        .filter(|q| q.starts_with("SELECT CAST(@@SESSION.") || q.starts_with("SELECT @@SESSION.sql_mode"));
    assert_eq!(asked.collect::<Vec<_>>(), Vec::<&String>::new(), "{what}: asked");
}

/// MariaDB 11.4 still takes the older names of the transaction settings and reports them in its
/// session state: `tx_read_only` makes the session read-only, and both come back tracked.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_keeps_the_tx_names_and_reports_them() {
    let test = "mariadb_keeps_the_tx_names_and_reports_them";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    if !server.mariadb {
        // MySQL has only the newer names (the older ones were removed in 8.0.3).
        return;
    }
    let opts = mysql_async::Opts::from_url(&url).expect("a mysql:// URL");
    let opts = mysql_async::OptsBuilder::from_opts(opts).prefer_socket(false);
    let mut c = mysql_async::Conn::new(opts).await.expect("the side connection opens");
    c.query_drop("SET SESSION session_track_system_variables = 'tx_read_only,tx_isolation'").await.unwrap();
    c.query_drop("SET SESSION tx_isolation = @@SESSION.tx_isolation, SESSION tx_read_only = ON").await.unwrap();
    let mut reported = Vec::new();
    let ok = c.last_ok_packet().expect("an OK packet");
    for change in ok.session_state_info().expect("session state") {
        if let Ok(mysql_async::SessionStateChange::SystemVariables(vars)) = change.decode() {
            for v in vars {
                reported.push((v.name_str().to_ascii_lowercase(), v.value_str().into_owned()));
            }
        }
    }
    reported.sort();
    assert_eq!(
        reported,
        [("tx_isolation".to_string(), "REPEATABLE-READ".to_string()), ("tx_read_only".to_string(), "ON".to_string())]
    );
    let ro: Option<String> = c.query_first("SELECT CAST(@@SESSION.tx_read_only AS CHAR)").await.unwrap();
    assert_eq!(ro.as_deref(), Some("ON"));
    let write = c.query_drop("CREATE TEMPORARY TABLE zz_x14_probe (a INT)").await;
    assert!(format!("{write:?}").contains("1792"), "a read-only session refuses a write: {write:?}");
    let _ = c.disconnect().await;
}

/// A session whose reports name one engine but no version it can be sure of (the greeting's
/// number is not the line's, or the line has none) names the transaction settings as every
/// version of that engine has them: MariaDB's older names (`tx_*`), MySQL's one name. Every
/// role connects, and the server reports the read-only it was given.
#[tokio::test(flavor = "multi_thread")]
async fn a_mariadb_of_unknown_version_takes_the_tx_names() {
    let test = "a_mariadb_of_unknown_version_takes_the_tx_names";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (greeting, line, want) = if server.mariadb {
        ("5.5.5-11.8.0-MariaDB", "SELECT 'x-MariaDB'", TX_NAMES)
    } else {
        ("8.4.99", "SELECT 'x'", TRANSACTION_NAMES)
    };
    let cases = [
        (Setup { greeting: Some(greeting), ..Setup::default() }, "Unknown(VersionsDisagree)"),
        (Setup { answer: Some(line), ..Setup::default() }, "Unknown(VersionUnknown)"),
    ];
    for (setup, version) in cases {
        for role in ROLES {
            let what = format!("{:?} {:?} {role:?}", setup.greeting, setup.answer);
            let run = setup.run(&url, role, test).await;
            let f = run.facts.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", run.outcome));
            assert_eq!(f.engine(), server.engine(), "{what}: {f:?}");
            assert_eq!(format!("{:?}", f.version), version, "{what}: {f:?}");
            assert_eq!(names_sent(&run.log, &what), want, "{what}");
            read_only_reported(&run, &what);
        }
    }
}

/// A MariaDB 10.11 version line, as a proxy in front of such a server passes it on.
const OLDER_MARIADB: &str = "10.11.9-MariaDB-ubu2204";

/// The names MariaDB before 11.1 lacks, in the order it refuses them in the settings.
const OLDER_MARIADB_LACKS: [&str; 2] = ["transaction_isolation", "transaction_read_only"];

/// A session whose greeting names the other engine (a proxy's) names its settings as the
/// server's version line says, not as the greeting implies: the transaction settings by the
/// line's engine and number (MariaDB's older `tx_*` names before 11.1), and the statement time
/// limit of the metadata and monitor sessions by the line's engine (`max_statement_time` on
/// MariaDB, `max_execution_time` on MySQL). Behind a proxy the greeting is the proxy's, and the
/// server is what runs the statements: the greeting's names, which the server lacks, failed the
/// session with `ERROR 1193` (unknown system variable), so the query session of a MariaDB before
/// 11.1 never opened, nor did the metadata and monitor sessions of any MariaDB, and the tree and
/// the monitor never loaded. Every role now connects with the server's read-only reported, and a
/// read-only query session holds its mode after each statement by the line's name. On MariaDB:
/// behind a MySQL 8.4.6 greeting with the server's own line, and with a 10.11 line from a proxy
/// that answers as MariaDB 10.11 does (it has no `transaction_*` names); on MySQL: behind
/// greetings of MariaDB 11.4 and 10.11.
#[tokio::test(flavor = "multi_thread")]
async fn disagreeing_reports_name_the_settings_as_the_version_line_says() {
    let test = "disagreeing_reports_name_the_settings_as_the_version_line_says";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let older = format!("SELECT '{OLDER_MARIADB}'");
    let setups = if server.mariadb {
        [
            (Setup { greeting: Some("8.4.6"), ..Setup::default() }, server.line.as_str()),
            (
                Setup {
                    greeting: Some("8.4.6"),
                    answer: Some(&older),
                    refuse: &OLDER_MARIADB_LACKS,
                    ..Setup::default()
                },
                OLDER_MARIADB,
            ),
        ]
    } else {
        [
            (Setup { greeting: Some("5.5.5-11.4.13-MariaDB"), ..Setup::default() }, server.line.as_str()),
            (Setup { greeting: Some("5.5.5-10.11.9-MariaDB"), ..Setup::default() }, server.line.as_str()),
        ]
    };
    for (setup, line) in setups {
        let (names, limit) = line_names(line);
        let other_limit = if limit == "max_statement_time" { "max_execution_time" } else { "max_statement_time" };
        for role in ROLES {
            let what = format!("{:?} {line} {role:?}", setup.greeting);
            let run = setup.run(&url, role, test).await;
            let f = run.facts.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", run.outcome));
            assert_engines_disagree(f, server.engine(), line, &what);
            assert_eq!(names_sent(&run.log, &what), names, "{what}");
            // The settings, right after the version read.
            let set = run.log.get(1).unwrap_or_else(|| panic!("{what}: {:?}", run.log));
            assert!(set.starts_with("SET NAMES utf8mb4, "), "{what}: {set}");
            assert_eq!(set.contains(limit), role != SessionRole::Query, "{what}: {set}");
            assert!(!set.contains(other_limit), "{what}: {set}");
            read_only_reported(&run, &what);
        }
        // A read-only query session holds its mode after each statement, before the next one.
        let what = format!("{:?} {line} read-only", setup.greeting);
        let (mut s, _) = TwoEngines::behind(&setup, &url, test, true, &[]).await;
        let from = s.proxy.queries().len();
        for (id, sql) in [(1, "SELECT 1 AS a"), (2, "SELECT 2 AS b")] {
            let got = s.ask_both(id, TwoEngines::execute(id, sql)).await;
            assert!(got.as_deref().is_ok_and(|ev| ev.starts_with("Page")), "{what}: {got:?}");
        }
        let sent: Vec<String> = s.proxy.queries()[from..]
            .iter()
            .filter(|q| !q.starts_with("SET SESSION sql_select_limit"))
            .cloned()
            .collect();
        let ro = names[0];
        let hold = format!("SET SESSION {ro} = IF(@@SESSION.{ro} = 1, 'ON', 'not on')");
        assert_eq!(
            sent.get(..3),
            Some(&["SELECT 1 AS a".to_string(), hold, "SELECT 2 AS b".to_string()][..]),
            "{what}"
        );
    }
}

/// A session straight to the server (its reports agree on a version it knows) names the
/// transaction settings as before: MySQL 8.4 and MariaDB 11.4 by the newer names.
#[tokio::test(flavor = "multi_thread")]
async fn agreeing_reports_of_a_known_version_keep_todays_names() {
    let test = "agreeing_reports_of_a_known_version_keep_todays_names";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    for role in ROLES {
        let what = format!("{role:?}");
        let run = Setup::default().run(&url, role, test).await;
        let f = run.facts.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", run.outcome));
        assert_eq!(f.version, Fact::Known(server.version), "{what}: {f:?}");
        let want = if server.mariadb && server.version < Version::new(11, 1, 0) { TX_NAMES } else { TRANSACTION_NAMES };
        assert_eq!(names_sent(&run.log, &what), want, "{what}");
        read_only_reported(&run, &what);
    }
}

// ── A count without a time limit gives up behind a lock on sessions whose reports agree ───────

/// The app's count of `shop.products` and its group count of `products.id`, as the core writes
/// them.
fn counts_of_products() -> (String, String) {
    use datarig_core::driver::{ColumnMeta, ValueKind};
    use datarig_core::query::{ColumnFacts, ColumnKind, GroupCount, TableName, Target, group_count};
    use datarig_core::sql::dialect::MySqlMode;
    let d = Dialect::MySql(MySqlMode::default());
    let t = TableName { database: None, schema: "shop".into(), name: "products".into() };
    let target = Target::new(d, vec![ColumnFacts::new("id", ColumnKind::Other)]);
    let meta = ColumnMeta::new("id".into(), "bigint unsigned".into(), ValueKind::Integer, None);
    let classifier = datarig_core::sql::risk::Classifier::new(Language::Sql(d));
    let g = GroupCount {
        table: &t,
        target: &target,
        column: &meta,
        enum_known: false,
        other: None,
        classifier: &classifier,
        read_only: false,
    };
    let count = "SELECT COUNT(*) FROM (\nSELECT * FROM `shop`.`products` WHERE (id > 1)\n) AS datarig_count";
    (count.to_string(), group_count(&g).expect("a group count"))
}

/// What a session sent of the read `sql`, a count or an export chunk (any text ending with what
/// follows its `SELECT`), asking `cmd` as run `id` (judged on both engines' rules when `both`, as
/// the app asks on a session whose reports name two engines), and the answer.
async fn read_sent(
    s: &mut TwoEngines,
    id: u64,
    sql: &str,
    cmd: DbCommand,
    both: bool,
) -> (Vec<String>, Result<String, DbError>) {
    let rest = sql.strip_prefix("SELECT ").or_else(|| sql.strip_prefix("SELECT\n")).expect("a SELECT");
    let from = s.proxy.queries().len();
    let got = if both { s.ask_both(id, cmd).await } else { s.ask(id, cmd).await };
    let sent = s.proxy.queries()[from..].iter().filter(|q| q.ends_with(rest)).cloned().collect();
    (sent, got)
}

/// A count or a group count of `sql`, as run `id`, with time limit `limit`.
fn count_cmd(group: bool, id: u64, sql: &str, limit: Option<Duration>) -> DbCommand {
    match group {
        true => DbCommand::GroupCount { id, sql: sql.into(), limit },
        false => DbCommand::Count { id, sql: sql.into(), limit },
    }
}

/// On a session whose greeting and version line name one engine (here through a proxy that
/// changes nothing), a count and a group count without a time limit carry the lock wait bound
/// alone, in the engine's form: MySQL's optimizer hint `SET_VAR(lock_wait_timeout=1)`, MariaDB's
/// `SET STATEMENT lock_wait_timeout = 1 FOR` (the session's own wait is longer). No time limit
/// is added. With a time limit the text is as before.
#[tokio::test(flavor = "multi_thread")]
async fn an_agreeing_sessions_count_without_a_time_limit_carries_the_lock_bound() {
    let test = "an_agreeing_sessions_count_without_a_time_limit_carries_the_lock_bound";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let proxy = Proxy::start(&upstream(&url)).await;
    let (tx, mut rx) = unbounded_channel();
    let o = ConnectOptions::new(PAGE, SessionRole::Query, &format!("x17{}-{test}", std::process::id()));
    let session = MyDriver.connect(&profile(&proxy.url(&url), "mysql"), SessionRole::Query, o, tx);
    let mut before = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Connected) => break,
            Some(DbEvent::ConnectFailed { error, .. }) => panic!("connect failed: {error:?}"),
            Some(ev) => before.push(ev),
            None => panic!("event channel closed"),
        }
    }
    assert!(!facts(&before).reports_disagree(), "{before:?}");
    let mut s = TwoEngines { proxy, session, rx };
    let (count, group) = counts_of_products();
    for (id, (is_group, sql)) in [(false, &count), (true, &group)].into_iter().enumerate() {
        let id = id as u64 * 10;
        let rest = sql.strip_prefix("SELECT ").or_else(|| sql.strip_prefix("SELECT\n")).unwrap();
        let (off, limited) = match server.mariadb {
            true => (
                format!("SET STATEMENT lock_wait_timeout = 1 FOR {sql}"),
                format!("SET STATEMENT max_statement_time = 30, lock_wait_timeout = 1 FOR {sql}"),
            ),
            false => (
                format!("SELECT /*+ SET_VAR(lock_wait_timeout=1) */ {rest}"),
                format!("SELECT /*+ MAX_EXECUTION_TIME(30000) SET_VAR(lock_wait_timeout=1) */ {rest}"),
            ),
        };
        let (sent, got) = read_sent(&mut s, id + 1, sql, count_cmd(is_group, id + 1, sql, None), false).await;
        assert_eq!(sent, [off], "without a time limit ({got:?})");
        assert!(got.is_ok(), "{got:?}");
        let thirty = Some(Duration::from_secs(30));
        let (sent, got) = read_sent(&mut s, id + 2, sql, count_cmd(is_group, id + 2, sql, thirty), false).await;
        assert_eq!(sent, [limited], "with a time limit, as before ({got:?})");
        assert!(got.is_ok(), "{got:?}");
    }
}

/// What a MariaDB 10.11 server answers `VERSION()` with, as a proxy in front of one passes it on.
const OLDER_MARIADB_ANSWER: &str = "SELECT '10.11.9-MariaDB-ubu2204'";

/// Greetings naming the other engine than the server's (a proxy's), each with the version line
/// a session reads behind it: on MariaDB a MySQL 8.4.6 greeting with the server's own line, and
/// with a 10.11 line from a proxy that answers as MariaDB 10.11 does (it has no `transaction_*`
/// names); on MySQL greetings of MariaDB 11.4 and 10.11.
fn behind_the_other_engine(server: &Server) -> [(Setup<'static>, String); 2] {
    if server.mariadb {
        [
            (Setup { greeting: Some("8.4.6"), ..Setup::default() }, server.line.clone()),
            (
                Setup {
                    greeting: Some("8.4.6"),
                    answer: Some(OLDER_MARIADB_ANSWER),
                    refuse: &OLDER_MARIADB_LACKS,
                    ..Setup::default()
                },
                OLDER_MARIADB.to_string(),
            ),
        ]
    } else {
        [
            (Setup { greeting: Some("5.5.5-11.4.13-MariaDB"), ..Setup::default() }, server.line.clone()),
            (Setup { greeting: Some("5.5.5-10.11.9-MariaDB"), ..Setup::default() }, server.line.clone()),
        ]
    }
}

/// A count's time limit, and its lock wait alone, as the engine version line `line` names
/// writes them around count `sql`: MariaDB's `SET STATEMENT … FOR` before it, MySQL's optimizer
/// hints after its `SELECT`.
fn bounded_as(line: &str, sql: &str) -> (String, String) {
    let rest = sql.strip_prefix("SELECT ").or_else(|| sql.strip_prefix("SELECT\n")).expect("a SELECT");
    match line.contains("MariaDB") {
        true => (
            format!("SET STATEMENT lock_wait_timeout = 1 FOR {sql}"),
            format!("SET STATEMENT max_statement_time = 30, lock_wait_timeout = 1 FOR {sql}"),
        ),
        false => (
            format!("SELECT /*+ SET_VAR(lock_wait_timeout=1) */ {rest}"),
            format!("SELECT /*+ MAX_EXECUTION_TIME(30000) SET_VAR(lock_wait_timeout=1) */ {rest}"),
        ),
    }
}

/// On a session whose greeting names the other engine, the allowlist's question before a count
/// names the session's isolation and time limit as the server's version line says, and a count
/// and a group count are bounded in the line's engine's form, as on a session straight to the
/// server: without a time limit by the lock wait alone, with one by the time limit too. Both are
/// counted. Before, the question named the time limit as the greeting's engine does, which the
/// server lacks (`ERROR 1193`, unknown system variable), and neither count reached the server.
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_sessions_counts_are_bounded_as_the_line_says() {
    let test = "a_disagreeing_sessions_counts_are_bounded_as_the_line_says";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (count, group) = counts_of_products();
    for (setup, line) in behind_the_other_engine(&server) {
        let (names, limit) = line_names(&line);
        let other_limit = if limit == "max_statement_time" { "max_execution_time" } else { "max_statement_time" };
        let (mut s, f) = TwoEngines::behind(&setup, &url, test, false, &[]).await;
        assert_engines_disagree(&f, server.engine(), &line, test);
        for (id, (is_group, sql)) in [(false, &count), (true, &group)].into_iter().enumerate() {
            let id = id as u64 * 10;
            let what = format!("{:?} {line} group {is_group}", setup.greeting);
            let (off, limited) = bounded_as(&line, sql);
            let from = s.proxy.queries().len();
            let (sent, got) = read_sent(&mut s, id + 1, sql, count_cmd(is_group, id + 1, sql, None), true).await;
            assert_eq!(sent, [off], "{what}: without a time limit ({got:?})");
            assert!(got.is_ok(), "{what}: {got:?}");
            // The question before it: the line's names of the isolation and the time limit.
            let asked: Vec<String> = s.proxy.queries()[from..].iter().filter(|q| !q.ends_with(sql)).cloned().collect();
            let isolation = format!("@@SESSION.{}", names[1]);
            assert!(asked.iter().any(|q| q.contains(&isolation) && q.contains(limit)), "{what}: {asked:?}");
            assert!(asked.iter().all(|q| !q.contains(other_limit)), "{what}: {asked:?}");
            let thirty = Some(Duration::from_secs(30));
            let (sent, got) = read_sent(&mut s, id + 2, sql, count_cmd(is_group, id + 2, sql, thirty), true).await;
            assert_eq!(sent, [limited], "{what}: with a time limit ({got:?})");
            assert!(got.is_ok(), "{what}: {got:?}");
        }
    }
}

/// A table of the test's own in `shop`, dropped when the guard goes (a panic too), after any
/// lock on it: the drop waits at most a few seconds for one.
struct OwnTable {
    url: String,
    name: String,
}

impl OwnTable {
    /// `shop.zz_x748_<what>_<pid>` with one row, on the server of `url`.
    async fn make(url: &str, what: &str) -> OwnTable {
        let name = format!("zz_x748_{what}_{}", std::process::id());
        let mut c = side(url).await;
        c.query_drop(format!("DROP TABLE IF EXISTS shop.{name}")).await.unwrap();
        c.query_drop(format!("CREATE TABLE shop.{name} (id INT PRIMARY KEY)")).await.unwrap();
        c.query_drop(format!("INSERT INTO shop.{name} VALUES (1)")).await.unwrap();
        c.disconnect().await.unwrap();
        OwnTable { url: url.to_string(), name }
    }

    /// `shop.<name>`.
    fn q(&self) -> String {
        format!("shop.{}", self.name)
    }
}

impl Drop for OwnTable {
    fn drop(&mut self) {
        let (url, drop) = (self.url.clone(), format!("DROP TABLE IF EXISTS shop.{}", self.name));
        let what = drop.clone();
        let done = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async move {
                let mut c = side(&url).await;
                c.query_drop("SET SESSION lock_wait_timeout = 10").await.map_err(|e| e.to_string())?;
                c.query_drop(drop).await.map_err(|e| e.to_string())?;
                c.disconnect().await.map_err(|e| e.to_string())
            })
        })
        .join();
        if !matches!(done, Ok(Ok(()))) {
            let _ = writeln!(std::io::stderr(), "warning: {what}: {done:?}");
        }
    }
}

/// A plain client connection to the server of `url`.
async fn side(url: &str) -> mysql_async::Conn {
    let opts = mysql_async::Opts::from_url(url).expect("a mysql:// URL");
    let opts = mysql_async::OptsBuilder::from_opts(opts).prefer_socket(false);
    mysql_async::Conn::new(opts).await.expect("the side connection opens")
}

/// A count with a time limit on a session whose greeting names the other engine is stopped by
/// the server at that limit: the limit is written as the engine the version line names reads
/// it. Behind a lock another session holds on the table (`LOCK TABLES … WRITE`), a count with a
/// limit of 400 ms is stopped then (`TimedOut`), before its lock wait of 1 s ends. MySQL's
/// optimizer hint is a comment to MariaDB: written in the form of a MySQL greeting, the count
/// would wait with no time limit (here up to the session's own lock wait of 3 s).
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_sessions_count_stops_at_its_time_limit() {
    let test = "a_disagreeing_sessions_count_stops_at_its_time_limit";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let t = OwnTable::make(&url, "limit").await;
    let counted = format!("SELECT COUNT(*) FROM (\nSELECT * FROM {} WHERE (id > 0)\n) AS datarig_count", t.q());
    let wait = "SET SESSION lock_wait_timeout = 3";
    for (n, (setup, line)) in behind_the_other_engine(&server).into_iter().enumerate() {
        let what = format!("{:?} {line}", setup.greeting);
        let (mut s, f) = TwoEngines::behind(&setup, &url, test, false, &[wait]).await;
        assert_engines_disagree(&f, server.engine(), &line, &what);
        let id = n as u64 * 10;
        let free = s.ask_both(id + 1, count_cmd(false, id + 1, &counted, Some(Duration::from_secs(30)))).await;
        assert_eq!(free, Ok("1".to_string()), "{what}: free");
        let mut b = side(&url).await;
        b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
        let limit = Duration::from_millis(400);
        let t0 = std::time::Instant::now();
        let got = s.ask_both(id + 2, count_cmd(false, id + 2, &counted, Some(limit))).await;
        let took = t0.elapsed();
        b.query_drop("UNLOCK TABLES").await.unwrap();
        b.disconnect().await.unwrap();
        assert_eq!(got, Err(DbError::TimedOut(limit)), "{what}: {took:?}");
        assert!(took < Duration::from_secs(1), "{what}: stopped at the limit, before the lock wait's: {took:?}");
    }
}

/// A keyset export of chunk `sql`, as run `id`, and the channel its rows go to.
fn chunk_cmd(id: u64, sql: &str) -> (DbCommand, tokio::sync::mpsc::Receiver<ExportBatch>) {
    let (sink, rx) = tokio::sync::mpsc::channel(8);
    (DbCommand::Export { id, sql: sql.into(), guard: ExportGuard::Keyset, sink, batch: 100 }, rx)
}

/// A keyset chunk's lock wait of 5 s as the engine version line `line` names writes it around
/// chunk `sql`: MariaDB's `SET STATEMENT … FOR` before it (never longer than the session's own
/// wait), MySQL's optimizer hint after its `SELECT`.
fn chunk_bounded_as(line: &str, sql: &str) -> String {
    let rest = sql.strip_prefix("SELECT ").expect("a SELECT");
    match line.contains("MariaDB") {
        true => format!("SET STATEMENT lock_wait_timeout = LEAST(@@SESSION.lock_wait_timeout, 5) FOR {sql}"),
        false => format!("SELECT /*+ SET_VAR(lock_wait_timeout=5) */ {rest}"),
    }
}

/// A keyset export chunk on a session whose greeting names the other engine carries its lock
/// wait in the form of the engine the version line names, and the server applies it. Free, the
/// chunk is exported. Behind a lock another session holds on the table (`LOCK TABLES … WRITE`),
/// it gives up at its lock wait of 5 s (`LockTimeout`), long before the session's own wait of
/// 30 s. Written in the form of the greeting, MariaDB reads MySQL's hint as a comment, so the
/// chunk waits as long as the session's own wait, and MySQL refuses MariaDB's `SET STATEMENT`
/// (`ERROR 1064`).
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_sessions_export_chunk_stops_at_its_lock_wait() {
    let test = "a_disagreeing_sessions_export_chunk_stops_at_its_lock_wait";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let t = OwnTable::make(&url, "chunk").await;
    let chunk = format!("SELECT * FROM `shop`.`{}` ORDER BY `id` LIMIT 10000", t.name);
    let wait = "SET SESSION lock_wait_timeout = 30";
    for (n, (setup, line)) in behind_the_other_engine(&server).into_iter().enumerate() {
        let what = format!("{:?} {line}", setup.greeting);
        let (mut s, f) = TwoEngines::behind(&setup, &url, test, false, &[wait]).await;
        assert_engines_disagree(&f, server.engine(), &line, &what);
        let id = n as u64 * 10;
        let (cmd, mut rx) = chunk_cmd(id + 1, &chunk);
        let (free, got) = read_sent(&mut s, id + 1, &chunk, cmd, true).await;
        assert_eq!(got, Ok("exported".to_string()), "{what}: free");
        let mut rows = 0;
        while let Some(batch) = rx.recv().await {
            if let ExportBatch::Rows(r) = batch {
                rows += r.len();
            }
        }
        assert_eq!(rows, 1, "{what}: the table's row");
        let mut b = side(&url).await;
        b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
        let (cmd, _rx) = chunk_cmd(id + 2, &chunk);
        let t0 = std::time::Instant::now();
        let (locked, got) = read_sent(&mut s, id + 2, &chunk, cmd, true).await;
        let took = t0.elapsed();
        b.query_drop("UNLOCK TABLES").await.unwrap();
        b.disconnect().await.unwrap();
        assert!(matches!(got, Err(DbError::LockTimeout(_))), "{what}: {got:?} after {took:?}");
        assert!(
            took >= Duration::from_secs(4) && took < Duration::from_secs(10),
            "{what}: stopped at the chunk's lock wait of 5 s, not the session's of 30 s: {took:?}"
        );
        let want = chunk_bounded_as(&line, &chunk);
        assert_eq!(free, std::slice::from_ref(&want), "{what}: free");
        assert_eq!(locked, [want], "{what}: behind the lock");
    }
}

// ── A metadata session reads the server's catalogue as its version line says ─────────────────

/// A metadata session and its events.
struct Meta {
    session: Session,
    rx: tokio::sync::mpsc::UnboundedReceiver<DbEvent>,
}

impl Meta {
    /// A metadata session on `url`, and the key catalogue it read as it opened.
    async fn open(url: &str, test: &str) -> (Meta, Result<datarig_core::driver::keys::KeyCatalog, DbError>) {
        let (tx, rx) = unbounded_channel();
        let role = SessionRole::Meta;
        let o = ConnectOptions::new(PAGE, role, &format!("x20{}-{test}", std::process::id()));
        let session = MyDriver.connect(&profile(url, "mysql"), role, o, tx);
        let mut m = Meta { session, rx };
        let keys = m
            .until(|ev| match ev {
                DbEvent::ConnectFailed { error, .. } => panic!("{test}: connect failed: {error:?}"),
                DbEvent::Keys(keys) => Some(keys.clone()),
                _ => None,
            })
            .await;
        (m, keys)
    }

    /// The first event `f` takes.
    async fn until<T>(&mut self, f: impl Fn(&DbEvent) -> Option<T>) -> T {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
                .await
                .expect("an event")
                .expect("the session goes on");
            if let Some(t) = f(&ev) {
                return t;
            }
        }
    }

    /// The structure of `shop.<table>`, and its keys that make an order total (as run `id`).
    async fn table(&mut self, id: u64, table: &str) -> (String, String) {
        let (schema, table) = ("shop".to_string(), table.to_string());
        self.session.send(DbCommand::LoadStructure { schema: schema.clone(), table: table.clone() });
        let structure = self
            .until(|ev| match ev {
                DbEvent::Structure { result, .. } => Some(format!("{result:?}")),
                _ => None,
            })
            .await;
        self.session.send(DbCommand::LoadTableKeys { id, schema, table });
        let keys = self
            .until(|ev| match ev {
                DbEvent::TableKeys { id: i, result } if *i == id => Some(format!("{result:?}")),
                _ => None,
            })
            .await;
        (structure, keys)
    }
}

/// What a key catalogue says of `shop.<table>`, and of the server's names and zone.
fn keys_of(keys: &Result<datarig_core::driver::keys::KeyCatalog, DbError>, table: &str) -> String {
    match keys {
        Ok(c) => {
            let t = c.table_id("shop", table).and_then(|id| c.table(id));
            format!("{t:?} {:?} {:?}", c.names(), c.server_zone())
        }
        Err(e) => format!("{e:?}"),
    }
}

/// A metadata session whose greeting names the other engine reads the server's catalogue as the
/// server's version line says: the profile's key catalogue, a table's structure and the keys
/// that make its order total are what a session straight to the server reads (`shop.products`
/// has a check and a JSON column, which MariaDB keeps as text with a check of its own). Before,
/// they were read as the greeting's engine has them: on MariaDB the structure read named
/// `partial_revokes` (`ERROR 1193`) and the JSON column was not marked in the keys; on MySQL
/// MariaDB's form of `CHECK_CONSTRAINTS` failed the key catalogue, the structure and the order
/// keys (`ERROR 1054`, unknown column).
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreeing_sessions_catalogue_reads_are_the_servers() {
    let test = "a_disagreeing_sessions_catalogue_reads_are_the_servers";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (mut direct, keys) = Meta::open(&url, test).await;
    assert!(keys.is_ok(), "straight to the server: {keys:?}");
    let want = (keys_of(&keys, "products"), direct.table(1, "products").await);
    assert!(want.1.0.starts_with("Ok("), "straight to the server: {}", want.1.0);
    assert!(want.1.1.starts_with("Ok("), "straight to the server: {}", want.1.1);
    assert!(want.1.0.contains("price"), "the check is read: {}", want.1.0);
    for (setup, line) in behind_the_other_engine(&server) {
        let what = format!("{:?} {line}", setup.greeting);
        let proxy = setup.proxy(&url).await;
        let (mut m, keys) = Meta::open(&proxy.url(&url), test).await;
        let got = (keys_of(&keys, "products"), m.table(1, "products").await);
        assert_eq!(got.0, want.0, "{what}: the key catalogue");
        assert_eq!(got.1.0, want.1.0, "{what}: the structure");
        assert_eq!(got.1.1, want.1.1, "{what}: the order keys");
    }
}

/// A statement whose call the session's server reads otherwise than the profile's other session
/// may have said, with the dialect that one reads it in: the other engine, and a sql mode with
/// `IGNORE_SPACE`.
fn read_otherwise(server: &Server) -> [(&'static str, Dialect); 2] {
    use datarig_core::sql::dialect::MySqlMode;
    let plain = MySqlMode::default();
    let spaced = MySqlMode { ignore_space: true, ..plain };
    match server.mariadb {
        true => [("DO BIN_TO_UUID(1)", Dialect::MySql(plain)), ("DO NOW ()", Dialect::MariaDb(spaced))],
        false => [("DO `DATABASE`()", Dialect::MariaDb(plain)), ("DO NOW ()", Dialect::MySql(spaced))],
    }
}

/// A command checked in another dialect than the session's is sent only when the session's own
/// dialect gives its text the same answer: one that differs fails as such and reaches no server.
/// Checked in the session's dialect it is sent, and so is a text both dialects read alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_judged_otherwise_than_the_session_judges_it_is_not_sent() {
    let test = "a_command_judged_otherwise_than_the_session_judges_it_is_not_sent";
    let Some(url) = my_url(test) else { return };
    let server = Server::of(&url).await;
    let (mut s, f) = TwoEngines::behind(&Setup::default(), &url, test, false, &[]).await;
    assert!(!f.reports_disagree(), "the session's reports agree");
    let own = match server.mariadb {
        true => Dialect::MariaDb(Default::default()),
        false => Dialect::MySql(Default::default()),
    };
    let judged = datarig_core::sql::risk::mysql::Judged::Own;
    let mut id = 0;
    let mut wrong = Vec::new();
    for (sql, other) in read_otherwise(&server) {
        for (text, dialect, sent) in [(sql, other, false), ("SELECT 1 AS a", other, true), (sql, own, true)] {
            id += 1;
            let from = s.proxy.queries().len();
            let command = Box::new(TwoEngines::execute(id, text));
            let got = s.ask(id, DbCommand::Judged { judged, dialect: Some(dialect), command }).await;
            let reached = s.proxy.queries()[from..].iter().any(|q| q == text);
            if reached != sent || matches!(got, Err(DbError::JudgedOtherwise)) == sent {
                wrong.push(format!("{text} read in {dialect:?}: {got:?}, reached the server: {reached}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A session whose server (or a proxy in front of it) reports no session state still follows its
/// client character set: it asks it at connect, and again after a statement that may have set it,
/// so the session's language says a foreign set (`gbk`) and the one it reads (`utf8mb4`) again.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreported_client_charset_is_asked() {
    use datarig_core::sql::dialect::MySqlMode;
    let test = "an_unreported_client_charset_is_asked";
    let Some(url) = my_url(test) else { return };
    let proxy = Proxy::start(&upstream(&url)).await;
    // The session's set-up asks for no report at all.
    proxy.fault_start(
        "SET NAMES utf8mb4, SESSION session_track_system_variables",
        Fault::Instead("SET NAMES utf8mb4, SESSION session_track_system_variables = ''".into()),
    );
    let (tx, mut rx) = unbounded_channel();
    let o = ConnectOptions::new(PAGE, SessionRole::Query, &format!("x8{}-{test}", std::process::id()));
    let session = MyDriver.connect(&profile(&proxy.url(&url), "mysql"), SessionRole::Query, o, tx);
    let mut said: Option<MySqlMode> = None;
    async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DbEvent>) -> DbEvent {
        tokio::time::timeout(Duration::from_secs(30), rx.recv()).await.expect("an answer").expect("open")
    }
    loop {
        match next(&mut rx).await {
            DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => said = Some(m),
            DbEvent::Connected => break,
            DbEvent::ConnectFailed { error, .. } => panic!("{error:?}"),
            _ => {}
        }
    }
    assert!(!proxy.fault_pending(), "the set-up went as the proxy changed it");
    assert!(said.is_some_and(|m| !m.foreign_charset), "{said:?}");
    for (id, (sql, foreign)) in (1..).zip([("SET NAMES gbk", true), ("SET NAMES utf8mb4", false)]) {
        let statements = vec![sql.to_string()];
        session.send(DbCommand::Execute {
            max_rows: None,
            id,
            statements,
            paging: PagingMode::NoHold,
            tx: TxRule::Auto,
        });
        let mut mode = None;
        loop {
            match next(&mut rx).await {
                DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => mode = Some(m),
                DbEvent::Done { id: i, .. } if i == id => break,
                DbEvent::Failed { error, .. } => panic!("{sql}: {error:?}"),
                _ => {}
            }
        }
        assert_eq!(mode.map(|m| m.foreign_charset), Some(foreign), "{sql}");
    }
    // Each switch is followed by a question that reads the client's set: the set alone, or, on a
    // session whose text is not read (every statement may then run code of the server's), all
    // the values the session follows.
    let log = proxy.queries();
    for sql in ["SET NAMES gbk", "SET NAMES utf8mb4"] {
        let at = log.iter().position(|q| q == sql).unwrap_or_else(|| panic!("{sql}: {log:?}"));
        let next = log.get(at + 1).map(String::as_str).unwrap_or("");
        assert!(next.starts_with("SELECT ") && next.ends_with("@@SESSION.character_set_client"), "{sql}: {log:?}");
    }
}
