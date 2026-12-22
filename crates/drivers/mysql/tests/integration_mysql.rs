//! Integration tests against a real MySQL loaded with `dev/init-mysql/*.sql`.
//!
//! Connection: `DATARIG_TEST_MYSQL_URL` (e.g. `mysql://datarig:datarig@127.0.0.1:53306/shop`).
//! The tests that look at the server from the side (`performance_schema`) or make accounts need
//! `DATARIG_TEST_MYSQL_ADMIN_URL` too (e.g. `mysql://root:datarig-root@127.0.0.1:53306/`).
//! * unset locally  -> each test prints a visible `SKIPPED` line to stderr and returns;
//! * unset with `DATARIG_REQUIRE_MYSQL=1` (CI's `integration` job) -> the test fails, so that
//!   job can never silently skip.
//!
//! Every object a test makes is named `zz_it_…` and dropped again, also when the test fails.
//!
//! `DATARIG_TEST_DIAL=tcp` runs the suite with every session, test connection and cancel going
//! through a dialer (`transport::TcpDialer`), as they do through an SSH tunnel; CI runs the
//! suite both ways.

use datarig_core::driver::{
    CancelFailure, Cell, ConnectOptions, DbCommand, DbError, DbEvent, Driver, EditFormat, ExplainFormat, MySqlEdit,
    PagingMode, PingError, Session, SessionRole, StatementInfo, TxRule, ValueKind,
};
use datarig_core::profile::ConnectionConfig;
use datarig_core::sql::dialect::{Dialect, DollarQuotes, Language, MySqlMode};
use datarig_core::sql::risk::AllowedFunction;
use datarig_core::sql::risk::mysql::Judge;
use datarig_core::transport::{Dialer, DialerRef, TcpDialer};
use datarig_driver_mysql::MyDriver;
use mysql_async::prelude::Queryable;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const PAGE: usize = 500;

fn require() -> bool {
    std::env::var("DATARIG_REQUIRE_MYSQL").is_ok_and(|v| v == "1")
}

fn env_url(var: &str, test: &str, example: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            if require() {
                panic!("{var} must be set when DATARIG_REQUIRE_MYSQL=1");
            }
            // Written to the real stderr handle so it is visible even with output capture.
            let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {var}={example}");
            None
        }
    }
}

fn my_url(test: &str) -> Option<String> {
    env_url("DATARIG_TEST_MYSQL_URL", test, "mysql://datarig:datarig@127.0.0.1:53306/shop")
}

/// The server's URL and an administrator's (root) URL, for the tests that need both.
fn urls(test: &str) -> Option<(String, String)> {
    let url = my_url(test)?;
    let admin = env_url("DATARIG_TEST_MYSQL_ADMIN_URL", test, "mysql://root:datarig-root@127.0.0.1:53306/")?;
    Some((url, admin))
}

/// The tag of test `test`'s sessions in this run (their `program_name` is
/// `datarig-<role>-<tag>`), so a test finds its own sessions on the server.
fn tag(test: &str) -> String {
    format!("it{}-{test}", std::process::id())
}

fn opts(role: SessionRole, test: &str) -> ConnectOptions {
    ConnectOptions::new(PAGE, role, &tag(test)).dialer(dialer())
}

/// The dialer every session of the run goes through (`DATARIG_TEST_DIAL=tcp`), or none.
fn dialer() -> Option<DialerRef> {
    run_dialer().map(|d| DialerRef(d as Arc<dyn Dialer>))
}

fn run_dialer() -> Option<Arc<TcpDialer>> {
    static DIALER: std::sync::OnceLock<Option<Arc<TcpDialer>>> = std::sync::OnceLock::new();
    DIALER
        .get_or_init(|| match std::env::var("DATARIG_TEST_DIAL").as_deref() {
            Ok("tcp") => Some(Arc::new(TcpDialer::default())),
            Ok("") | Err(_) => None,
            Ok(other) => panic!("DATARIG_TEST_DIAL={other}: only `tcp` is known"),
        })
        .clone()
}

/// The profile of `url`, in the TLS mode `DATARIG_TEST_MYSQL_SSLMODE` names (unset: `DISABLED`,
/// as these tests were written; CI runs them once more with `PREFERRED`, over TLS).
fn profile(url: &str) -> ConnectionConfig {
    let sslmode = std::env::var("DATARIG_TEST_MYSQL_SSLMODE").unwrap_or_else(|_| "DISABLED".into());
    ConnectionConfig {
        name: "it".into(),
        driver: "mysql".into(),
        dsn: Some(url.to_string()),
        sslmode,
        ..Default::default()
    }
}

/// `url` with another user and password.
fn as_user(url: &str, user: &str, password: &str) -> String {
    let mut d = datarig_core::profile::dsn::parse(url).expect("a mysql:// URL");
    d.user = user.to_string();
    d.password = Some(password.to_string());
    datarig_core::profile::dsn::format(&d)
}

/// `url` with another database (`""`: none).
fn in_database(url: &str, database: &str) -> String {
    let mut d = datarig_core::profile::dsn::parse(url).expect("a mysql:// URL");
    d.database = database.to_string();
    datarig_core::profile::dsn::format(&d)
}

struct Conn {
    session: Session,
    rx: UnboundedReceiver<DbEvent>,
}

impl Conn {
    /// A session of `url`'s profile for test `test`, read-only or not, once it connected.
    async fn open(url: &str, role: SessionRole, read_only: bool, test: &str) -> Conn {
        let mut c = Conn::start(url, role, read_only, test);
        let encryption = c.wait(|e| matches!(e, DbEvent::Encryption(_)), 15).await;
        // A run over TLS (`DATARIG_TEST_MYSQL_SSLMODE`) is over TLS indeed: the server offers it.
        let tls = std::env::var("DATARIG_TEST_MYSQL_SSLMODE").is_ok_and(|m| !m.eq_ignore_ascii_case("DISABLED"));
        if tls {
            let encrypted = matches!(encryption, DbEvent::Encryption(datarig_core::tls::Encryption::Tls { .. }));
            assert!(encrypted, "{encryption:?}");
        }
        c.wait(|e| matches!(e, DbEvent::Connected), 15).await;
        c
    }

    /// [`Conn::open`] with options `o`.
    async fn open_opts(url: &str, role: SessionRole, o: ConnectOptions) -> Conn {
        let (tx, rx) = unbounded_channel();
        let session = MyDriver.connect(&profile(url), role, o, tx);
        let mut c = Conn { session, rx };
        c.wait(|e| matches!(e, DbEvent::Connected), 15).await;
        c
    }

    fn start(url: &str, role: SessionRole, read_only: bool, test: &str) -> Conn {
        let (tx, rx) = unbounded_channel();
        let session = MyDriver.connect(&profile(url), role, opts(role, test).read_only(read_only), tx);
        Conn { session, rx }
    }

    /// Wait for the first event matching `pred` (other events are dropped).
    async fn wait(&mut self, pred: impl Fn(&DbEvent) -> bool, secs: u64) -> DbEvent {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.rx.recv()).await {
                Ok(Some(DbEvent::ConnectFailed { error, .. })) => panic!("connect failed: {error:?}"),
                Ok(Some(ev)) if pred(&ev) => return ev,
                Ok(Some(_)) => {}
                Ok(None) => panic!("event channel closed"),
                Err(_) => panic!("timed out after {secs}s waiting for event"),
            }
        }
    }

    /// Every event up to and with the terminal one of run `id` (its first page, `Done` or
    /// `Failed`).
    async fn answer(&mut self, id: u64) -> Vec<DbEvent> {
        let mut out = Vec::new();
        loop {
            let ev = self.next(60).await;
            let end = matches!(&ev, DbEvent::Page { id: i, columns: Some(_), .. }
                | DbEvent::Done { id: i, .. } | DbEvent::Failed { id: i, .. } if *i == id);
            if let DbEvent::ConnectFailed { error, .. } = &ev {
                panic!("connect failed: {error:?}");
            }
            out.push(ev);
            if end {
                return out;
            }
        }
    }

    /// Run `sql` (one statement or several) as run `id`, not held: its events up to its answer.
    async fn run(&mut self, id: u64, sql: &[&str]) -> Vec<DbEvent> {
        self.run_as(id, sql, PagingMode::NoHold).await
    }

    async fn run_as(&mut self, id: u64, sql: &[&str], paging: PagingMode) -> Vec<DbEvent> {
        let statements = sql.iter().map(|s| s.to_string()).collect();
        self.session.send(DbCommand::Execute { max_rows: None, id, statements, paging, tx: TxRule::Auto });
        self.answer(id).await
    }

    /// Run `sql` and expect it to succeed (its answer).
    async fn ok(&mut self, id: u64, sql: &str) -> DbEvent {
        let evs = self.run(id, &[sql]).await;
        let last = evs.into_iter().last().unwrap();
        assert!(!matches!(last, DbEvent::Failed { .. }), "{sql}: {last:?}");
        last
    }

    /// The first event, whatever it is.
    async fn next(&mut self, secs: u64) -> DbEvent {
        match tokio::time::timeout(Duration::from_secs(secs), self.rx.recv()).await {
            Ok(Some(ev)) => ev,
            Ok(None) => panic!("event channel closed"),
            Err(_) => panic!("timed out after {secs}s waiting for an event"),
        }
    }
}

/// A plain client connection to look at the server from the side.
async fn side(url: &str) -> mysql_async::Conn {
    let opts = mysql_async::Opts::from_url(url).expect("a mysql:// URL");
    let opts = mysql_async::OptsBuilder::from_opts(opts).prefer_socket(false);
    mysql_async::Conn::new(opts).await.expect("the side connection opens")
}
/// Runs the drop `sql` on a connection of its own to `url` (the server that made the object), on
/// a thread of its own (the test's runtime may be shutting down), and writes a warning on stderr
/// when it fails, also when the connection does not open.
fn drop_or_warn(url: &str, sql: &str) {
    let (url, owned) = (url.to_string(), sql.to_string());
    let done = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async move {
            let mut c = side(&url).await;
            c.query_drop(owned).await.map_err(|e| e.to_string())?;
            c.disconnect().await.map_err(|e| e.to_string())
        })
    })
    .join();
    if !matches!(done, Ok(Ok(()))) {
        let _ = writeln!(std::io::stderr(), "warning: {sql}: {done:?}");
    }
}

/// Whether the server is MariaDB, from its own version line (asked once per process).
async fn mariadb(url: &str) -> bool {
    if let Some(m) = MARIADB.get() {
        return *m;
    }
    let mut c = side(url).await;
    let m = is_mariadb(&mut c).await;
    c.disconnect().await.unwrap();
    m
}

static MARIADB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// [`mariadb`], once it was asked.
fn mariadb_cached() -> bool {
    *MARIADB.get().expect("asked already")
}

/// [`mariadb`], asked on connection `c`.
async fn is_mariadb(c: &mut mysql_async::Conn) -> bool {
    if let Some(m) = MARIADB.get() {
        return *m;
    }
    let line: String = c.query_first("SELECT VERSION()").await.unwrap().expect("a version");
    *MARIADB.get_or_init(|| line.contains("MariaDB"))
}

/// Whether the server is a MariaDB older than `major.minor` (asked once per process).
async fn mariadb_older_than(url: &str, major: u16, minor: u16) -> bool {
    use datarig_core::engine::Version;
    static MARIADB_VERSION: std::sync::OnceLock<Option<Version>> = std::sync::OnceLock::new();
    let v = match MARIADB_VERSION.get() {
        Some(v) => *v,
        None => {
            let mut c = side(url).await;
            let line: String = c.query_first("SELECT VERSION()").await.unwrap().expect("a version");
            let _ = c.disconnect().await;
            let v = Version::parse(&line).expect("the version line starts with its number");
            *MARIADB_VERSION.get_or_init(|| line.contains("MariaDB").then_some(v))
        }
    };
    v.is_some_and(|v| v < Version::new(major, minor, 0))
}

/// Whether the server is a MariaDB older than 11.1, which names the transaction settings only
/// `tx_read_only` and `tx_isolation`.
async fn older_tx_names(url: &str) -> bool {
    mariadb_older_than(url, 11, 1).await
}

/// `sql` with the transaction settings named as the server names them: on a MariaDB older than
/// 11.1, `tx_isolation` and `tx_read_only` for `transaction_isolation` and
/// `transaction_read_only`.
async fn tx_names(url: &str, sql: &str) -> String {
    if older_tx_names(url).await {
        sql.replace("transaction_isolation", "tx_isolation").replace("transaction_read_only", "tx_read_only")
    } else {
        sql.to_string()
    }
}

/// InnoDB's lists of transactions and locks (`information_schema.INNODB_TRX` and the like) come
/// from a cache the server fills again only once nobody has read it for 100 ms: a read sooner
/// returns the earlier snapshot, so a reader that polls, or tests that read at once, can see a
/// transaction long after it began (or ended). Held while reading them, this makes the reads of
/// this process go one at a time, each more than 100 ms after the last one ended, so each sees
/// the server's lists as they are.
struct InnodbLists(tokio::sync::MutexGuard<'static, Option<Instant>>);

impl Drop for InnodbLists {
    fn drop(&mut self) {
        *self.0 = Some(Instant::now());
    }
}

async fn innodb_lists() -> InnodbLists {
    static LAST_READ: tokio::sync::Mutex<Option<Instant>> = tokio::sync::Mutex::const_new(None);
    let last = LAST_READ.lock().await;
    if let Some(at) = *last {
        tokio::time::sleep_until((at + Duration::from_millis(150)).into()).await;
    }
    InnodbLists(last)
}

/// The collation of a text column in `datarig` that a column of `shop` references: none of its
/// own on MySQL; on MariaDB, whose foreign keys need one collation and whose databases here have
/// two, `shop`'s.
async fn referenced_collation(a: &mut mysql_async::Conn) -> String {
    if !is_mariadb(a).await {
        return String::new();
    }
    let shop: String = a
        .query_first("SELECT DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = 'shop'")
        .await
        .unwrap()
        .expect("shop's collation");
    format!(" COLLATE {shop}")
}

/// What MariaDB does not offer, or does otherwise, said on stderr with why (written to the
/// real stderr handle, as the `SKIPPED` lines).
fn not_on_mariadb(test: &str, reason: &str) {
    let _ = writeln!(std::io::stderr(), "MARIADB {test}: {reason}");
}

/// Why MariaDB gives no plan: its `EXPLAIN` has no tree format and no `ANALYZE`.
const NO_PLANS: &str = "no plans are offered, its EXPLAIN has no tree format and no ANALYZE";
/// Why MariaDB gives no estimate: an estimate is read from a plan.
/// `name` as a trigger's statement is typed: MySQL prints the statement with its names quoted
/// whatever was typed, MariaDB keeps it as typed, so there they are typed quoted.
fn typed(mariadb: bool, name: &str) -> String {
    if mariadb { format!("`{name}`") } else { name.to_string() }
}

/// Whether `ev` is MariaDB's answer to a plan statement it has no plan for: the server's syntax
/// error, or the driver's refusal unsent.
fn no_plan(ev: Option<&DbEvent>) -> bool {
    match ev {
        Some(DbEvent::Failed { error: DbError::Server(m), .. }) => m.starts_with("ERROR 1064 "),
        Some(DbEvent::Failed { error: DbError::NotSupported, .. }) => true,
        _ => false,
    }
}

/// What a MariaDB server answers to whether it reads a time zone offset after a time: never.
const MARIADB_OFFSETS: datarig_core::engine::Support =
    datarig_core::engine::Fact::No(datarig_core::engine::Why::NotOnEngine);
/// Whether the server of `facts` reads a time zone offset after a `TIMESTAMP`'s value, as the
/// test knows it: MySQL from 8.0.19 (older: too old; a version not known: not known), MariaDB
/// never.
fn offsets_expected(facts: &datarig_core::engine::ServerFacts) -> datarig_core::engine::Support {
    use datarig_core::engine::{EngineFacts, Fact, Version, Why};
    let since = Version::new(8, 0, 19);
    match (&facts.detail, &facts.version) {
        (EngineFacts::MySql(_), Fact::Known(v)) if *v >= since => Fact::Known(()),
        (EngineFacts::MySql(_), Fact::Known(_)) => Fact::No(Why::VersionTooOld { needed: since }),
        (EngineFacts::MySql(_), Fact::No(why) | Fact::Unknown(why)) => Fact::Unknown(why.clone()),
        (EngineFacts::MariaDb(_), _) => Fact::No(Why::NotOnEngine),
        (
            EngineFacts::Postgres(_) | EngineFacts::Sqlite(_) | EngineFacts::SqlServer(_) | EngineFacts::MongoDb(_),
            _,
        ) => {
            panic!("not a MySQL-family server: {facts:?}")
        }
    }
}

/// A known fault on MariaDB, not checked there until it is mended.
const TIMESTAMP_OFFSET: &str = "known bug, TIMESTAMP values copied as SQL carry an offset MariaDB does not read";
/// Why MariaDB has no `caching_sha2_password` account.
const NO_SHA2: &str = "no caching_sha2_password account can be made, the server has no such plugin";

/// The connection ids of test `test`'s sessions of role `role`, by their `program_name`.
async fn sessions_of(admin: &mut mysql_async::Conn, role: SessionRole, test: &str) -> Vec<u64> {
    let program = format!("datarig-{}-{}", role.tag(), tag(test));
    admin
        .exec(
            "SELECT PROCESSLIST_ID FROM performance_schema.session_connect_attrs \
             WHERE ATTR_NAME = 'program_name' AND ATTR_VALUE = ? ORDER BY PROCESSLIST_ID",
            (program,),
        )
        .await
        .expect("session_connect_attrs reads")
}

/// A session variable of connection `id`, as the server has it. MariaDB shows no session's
/// variables to another: there, the value a session of its own gets from the set-up statement
/// `id` ran (in its history), so only for a variable that statement sets.
async fn variable_of(admin: &mut mysql_async::Conn, id: u64, name: &str) -> Option<String> {
    if is_mariadb(admin).await {
        let ran = statements_of(admin, id).await;
        let setup = ran.iter().find(|s| s.starts_with("SET NAMES utf8mb4, SESSION session_track_system_variables"));
        let setup = setup.unwrap_or_else(|| panic!("the set-up of {id} in its history: {ran:?}"));
        let mut own = mysql_async::Conn::new(admin.opts().clone()).await.expect("a connection of its own");
        own.query_drop(setup).await.expect("the set-up runs again");
        let v = own
            .exec_first(
                "SELECT VARIABLE_VALUE FROM information_schema.SESSION_VARIABLES WHERE VARIABLE_NAME = ?",
                (name.to_uppercase(),),
            )
            .await
            .expect("SESSION_VARIABLES reads");
        own.disconnect().await.unwrap();
        return v;
    }
    admin
        .exec_first(
            "SELECT v.VARIABLE_VALUE FROM performance_schema.variables_by_thread v \
             JOIN performance_schema.threads t ON t.THREAD_ID = v.THREAD_ID \
             WHERE t.PROCESSLIST_ID = ? AND v.VARIABLE_NAME = ?",
            (id, name),
        )
        .await
        .expect("variables_by_thread reads")
}

/// Test `test`'s one session of `role`.
async fn only_session(admin: &mut mysql_async::Conn, role: SessionRole, test: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ids = sessions_of(admin, role, test).await;
        if let [id] = ids[..] {
            return id;
        }
        assert!(Instant::now() < deadline, "sessions of {role:?}: {ids:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_session_says_how_its_text_is_read() {
    let Some(url) = my_url("a_query_session_says_how_its_text_is_read") else { return };
    let mut c = Conn::start(&url, SessionRole::Query, false, "a_query_session_says_how_its_text_is_read");
    assert!(matches!(c.next(15).await, DbEvent::Server(_)), "what the server is, first");
    assert!(matches!(c.next(15).await, DbEvent::Encryption(_)), "how its traffic goes, second");
    assert!(matches!(c.next(15).await, DbEvent::Isolation(_)), "its level, before it is connected");
    let DbEvent::Language(Language::Sql(said @ (Dialect::MySql(mode) | Dialect::MariaDb(mode)))) = c.next(5).await
    else {
        panic!("the language comes before Connected")
    };
    assert!(matches!(c.next(15).await, DbEvent::Connected));
    // The dev server runs the default sql mode.
    assert_eq!((mode.ansi_quotes, mode.no_backslash_escapes), (false, false));
    let mut probe = side(&url).await;
    let version: String = probe.query_first("SELECT VERSION()").await.unwrap().unwrap();
    let mut parts = version.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<u16>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    // `select $$` is a syntax error from MySQL 8.1 on (MySQL's client then reads dollar quotes);
    // MariaDB reads `$$` as a name.
    let mariadb = version.contains("MariaDB");
    let dollar_quotes = if !mariadb && (major, minor) >= (8, 1) { DollarQuotes::Read } else { DollarQuotes::NotRead };
    let mode = MySqlMode { dollar_quotes, ..MySqlMode::default() };
    // Which server it is: the read check counts only the functions MariaDB provides as built-ins.
    let expected = if mariadb { Dialect::MariaDb(mode) } else { Dialect::MySql(mode) };
    assert_eq!(said, expected, "{version}");
    probe.disconnect().await.unwrap();
}

/// The isolation level a run's events report last, if any: `Some(None)` for "not known".
fn isolation_of(evs: &[DbEvent]) -> Option<Option<datarig_core::driver::Isolation>> {
    evs.iter().rev().find_map(|e| match e {
        DbEvent::Isolation(i) => Some(*i),
        _ => None,
    })
}

/// A query session says the level its transactions run in when it connects and when the user
/// sets the session's; a level set for the next transaction only is not known until a
/// transaction starts or ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_session_reports_its_isolation_level() {
    use datarig_core::driver::Isolation;
    let test = "a_query_session_reports_its_isolation_level";
    let Some(url) = my_url(test) else { return };
    let mut c = Conn::start(&url, SessionRole::Query, false, test);
    let DbEvent::Isolation(first) = c.wait(|e| matches!(e, DbEvent::Isolation(_)), 15).await else { unreachable!() };
    let mut probe = side(&url).await;
    let level: String =
        probe.query_first(tx_names(&url, "SELECT @@SESSION.transaction_isolation").await).await.unwrap().unwrap();
    probe.disconnect().await.unwrap();
    assert_eq!(first, Isolation::from_name(&level), "at connect: {level}");
    assert!(first.is_some(), "the dev server reports it");
    let evs = c.run(1, &["SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "{evs:?}");
    let evs = c.run(2, &["SET autocommit = 0"]).await;
    assert!(evs.iter().any(|e| matches!(e, DbEvent::Autocommit(false))), "{evs:?}");
    assert_eq!(isolation_of(&evs), None, "autocommit leaves the level as it is: {evs:?}");
    let evs = c.run(3, &["SET autocommit = 1"]).await;
    assert!(evs.iter().any(|e| matches!(e, DbEvent::Autocommit(true))), "{evs:?}");
    // The next transaction only: the session's level stays, the next one's is not known.
    let evs = c.run(4, &["SET TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    c.ok(5, "START TRANSACTION").await;
    let evs = c.run(6, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "that transaction ended: {evs:?}");
    let evs = c.run(7, &[&tx_names(&url, "SET @@transaction_isolation = 'READ-COMMITTED'").await]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    // Setting the session's level clears the pending one on the server, but the session keeps
    // it not known until a transaction starts or ends.
    let evs = c.run(8, &[&tx_names(&url, "SET SESSION transaction_isolation = 'READ-COMMITTED'").await]).await;
    assert_eq!(isolation_of(&evs), None, "still not known: {evs:?}");
    let evs = c.run(9, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "the session's again: {evs:?}");
}

/// A session's level set while a transaction is open is the next transaction's: the open one
/// keeps the level it started in (and one a `SET TRANSACTION` left not known stays so), and
/// the session reports that one until it ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_level_set_in_a_transaction_is_the_next_ones() {
    use datarig_core::driver::Isolation;
    let test = "a_level_set_in_a_transaction_is_the_next_ones";
    let Some(url) = my_url(test) else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = c.run(1, &["SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "{evs:?}");
    let evs = c.run(2, &["START TRANSACTION"]).await;
    assert_eq!(isolation_of(&evs), None, "it runs in the session's level: {evs:?}");
    let evs = c.run(3, &["SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), None, "the open transaction stays SERIALIZABLE: {evs:?}");
    let evs = c.run(4, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "the next one's: {evs:?}");
    // A level for the next transaction only: that transaction's is not known, whatever the
    // session's is set to while it is open.
    let evs = c.run(5, &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    c.ok(6, "START TRANSACTION").await;
    let evs = c.run(7, &["SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), None, "still not known: {evs:?}");
    let evs = c.run(8, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "{evs:?}");
}

/// A count keeps the session's transaction state as it was: with no transaction open it reads in
/// one of its own that it ends, so a level the session sets afterwards is known at once; inside an
/// open `SERIALIZABLE` transaction it is refused, and that transaction keeps the level it started
/// in until it ends. After a level set for the next transaction only, a count with no transaction open is
/// refused (it would use that level up), and the level is not said as known until a
/// transaction ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_leaves_the_transactions_level_as_it_was() {
    use datarig_core::driver::Isolation;
    let test = "a_count_leaves_the_transactions_level_as_it_was";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "fix2count", 10).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let counted = format!("SELECT COUNT(*) FROM (SELECT id FROM {}) AS datarig_count", t.q());
    let evs = c.run(1, &["SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "{evs:?}");
    c.ok(2, "SET SESSION autocommit = 0").await;
    // No transaction open: the count ends its own, nothing stays open.
    assert_eq!(count(&mut c, 3, counted.clone()).await.0, Ok(10));
    let evs = c.run(4, &["SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "no transaction is open: {evs:?}");
    // Inside an open transaction at SERIALIZABLE: the count is refused (its read would lock
    // every row), and the transaction keeps its level.
    c.ok(5, "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    c.ok(6, "START TRANSACTION").await;
    assert_eq!(count(&mut c, 7, counted.clone()).await.0, Err(DbError::LockingRead));
    let evs = c.run(8, &["SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), None, "the open transaction stays SERIALIZABLE: {evs:?}");
    let evs = c.run(9, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "the next one's: {evs:?}");
    // A level for the next transaction only, then a count with no transaction open: refused, so
    // as not to use that level up; which level the next transaction runs in is not said as known
    // until it ends.
    let evs = c.run(10, &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    assert_eq!(count(&mut c, 11, counted.clone()).await.0, Err(DbError::NextTransactionSet));
    let evs = c.run(12, &["START TRANSACTION"]).await;
    assert_eq!(isolation_of(&evs), None, "still not known: {evs:?}");
    let evs = c.run(13, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "the session's again: {evs:?}");
}

/// An executable comment for MySQL 8 (`/*!80000 … */`): MySQL runs what it holds, MariaDB runs
/// none of it (it skips every five-digit version from 50700 to 99999). So after
/// `/*!80000 SET TRANSACTION … */` a count is refused on MySQL (the next transaction may have
/// settings of its own, which the count would use up) and runs on MariaDB, where nothing was set.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_ignores_a_mysql8_version_comment() {
    let test = "mariadb_ignores_a_mysql8_version_comment";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "versioncomment", 10).await;
    let mut a = side(&admin).await;
    let maria = is_mariadb(&mut a).await;
    // The server's own reading, from the side.
    let row: mysql_async::Row = a.query_first("SELECT 1 /*!80000 , 2 */").await.unwrap().expect("a row");
    assert_eq!(row.len(), if maria { 1 } else { 2 }, "what the server ran of the comment");
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let counted = format!("SELECT COUNT(*) FROM (SELECT id FROM {}) AS datarig_count", t.q());
    c.ok(1, "/*!80000 SET TRANSACTION ISOLATION LEVEL SERIALIZABLE */").await;
    let want = if maria { Ok(10) } else { Err(DbError::NextTransactionSet) };
    assert_eq!(count(&mut c, 2, counted).await.0, want);
}

/// MariaDB's own executable comments (`/*M! … */`, versioned too) on a session whose reports
/// agree: on MariaDB, which runs what they hold, a run holding one is refused before anything of
/// it is sent (also a capped read); on MySQL they are plain comments and the text runs as before.
/// A count around it is not the user's text, and its own check refuses it on both. `/*! … */` runs on both, as before.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_only_comments_are_refused_on_mariadb_and_comments_on_mysql() {
    let test = "mariadb_only_comments_are_refused_on_mariadb_and_comments_on_mysql";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "mcomment", 10).await;
    let maria = mariadb(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let refused =
        |evs: &[DbEvent]| matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CommentUnsupported, .. }));
    // Nothing of a refused command runs: the variable it would set stays unset.
    let evs = c.run(1, &["SET @zz_mc_a = 1 /*M! , @zz_mc_b = 2 */"]).await;
    assert_eq!(refused(&evs), maria, "{evs:?}");
    let evs = c.run(2, &["SELECT @zz_mc_a, @zz_mc_b"]).await;
    let row = page_of(&evs).1[0].clone();
    let want = if maria { [None, None] } else { [Some("1".to_string()), None] };
    assert_eq!(row, want, "{evs:?}");
    for (id, sql) in
        [(3, "SELECT 1 /*M! , 2 */"), (4, "/*M!100500 SELECT 1 */ SELECT 1"), (5, "SELECT 1; SELECT 2 /*M! , 3 */")]
    {
        let statements: Vec<&str> = sql.split("; ").collect();
        let evs = c.run(id, &statements).await;
        assert_eq!(refused(&evs), maria, "{sql}: {evs:?}");
        if !maria {
            assert_eq!(page_of(&evs).0.len(), 1, "a plain comment on MySQL: {sql}");
        }
    }
    // A capped read whose limit only the comment holds, and a count.
    let capped = format!("SELECT id FROM {} /*M! LIMIT 3 */", t.q());
    c.session.send(DbCommand::Execute {
        max_rows: Some(5),
        id: 6,
        statements: vec![capped.clone()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    let evs = c.answer(6).await;
    assert_eq!(refused(&evs), maria, "{capped}: {evs:?}");
    let counted = format!("SELECT COUNT(*) FROM (SELECT id FROM {} /*M! LIMIT 3 */) AS datarig_count", t.q());
    // A count is text the app writes around a result that ran already: the count's own check
    // reads an executable comment as not repeatable, on both.
    let got = count(&mut c, 7, counted).await.0;
    assert!(matches!(got, Err(DbError::NotRepeatable(_))), "{got:?}");
    // MySQL's form runs on both.
    let evs = c.run(8, &["SELECT 1 /*! , 2 */"]).await;
    assert_eq!(page_of(&evs).0.len(), 2, "{evs:?}");
}

/// Startup SQL is text the user wrote: on MariaDB a start-up statement holding the characters
/// `/*M!` fails the connection before it is sent, with its place among the statements; on MySQL
/// it runs as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_startup_statement_holding_mariadb_comment_characters_fails_on_mariadb() {
    let test = "a_startup_statement_holding_mariadb_comment_characters_fails_on_mariadb";
    let Some((url, admin)) = urls(test) else { return };
    let maria = mariadb(&admin).await;
    let got = starting(&url, SessionRole::Query, test, false, &["SET @zz_st_a = 1", "SET @zz_st_b = '/*M!'"]).await;
    match (maria, got) {
        (true, Err(DbError::SessionSql { index, error, .. })) => {
            assert_eq!((index, *error), (1, DbError::CommentUnsupported));
        }
        (false, Ok((mut c, _))) => {
            let evs = c.run(1, &["SELECT @zz_st_b"]).await;
            assert_eq!(page_of(&evs).1[0][0].as_deref(), Some("/*M!"), "{evs:?}");
        }
        (maria, got) => panic!("MariaDB {maria}: {:?}", got.err()),
    }
}

/// User text holding the bytes `/*M!` is refused on MariaDB wherever they are, in a string or a
/// quoted name too (no reading of the text decides it), and nothing of it runs; on MySQL it runs
/// as before. A count the app writes around a value it quotes itself (an edit's check) is sent
/// on both.
#[tokio::test(flavor = "multi_thread")]
async fn user_text_holding_mariadb_comment_bytes_is_refused_on_mariadb() {
    let test = "user_text_holding_mariadb_comment_bytes_is_refused_on_mariadb";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "mcbytes", &["CREATE TABLE {t} (id INT PRIMARY KEY, v TEXT)"]).await;
    let maria = mariadb(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let refused =
        |evs: &[DbEvent]| matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CommentUnsupported, .. }));
    let insert = format!("INSERT INTO {} (id, v) VALUES (1, '/*M!')", t.q());
    let evs = c.run(1, &[&insert]).await;
    assert_eq!(refused(&evs), maria, "{evs:?}");
    for (id, sql) in [(2, "SELECT '/*M!' AS v"), (3, "SELECT 1 AS `/*M!`")] {
        let evs = c.run(id, &[sql]).await;
        assert_eq!(refused(&evs), maria, "{sql}: {evs:?}");
    }
    c.ok(4, &format!("INSERT INTO {} (id, v) VALUES (2, CONCAT('/*', 'M!'))", t.q())).await;
    // An edit's check, as the app writes it around a value it quotes.
    let check = format!("SELECT COUNT(*) FROM {} WHERE `v` = '/*M!'", t.q());
    let rows = if maria { 1 } else { 2 };
    assert_eq!(count(&mut c, 5, check).await.0, Ok(rows), "a count the app writes is sent");
}

/// A versioned executable comment the server skips (`/*!99999 … */`, a version above any
/// server's) is a comment to it, whatever its body holds: a `/*M! … */` after it is MariaDB's
/// code, and MariaDB refuses the text before anything of it is sent. MySQL runs the text as
/// before.
#[tokio::test(flavor = "multi_thread")]
async fn a_mariadb_only_comment_after_a_skipped_version_comment_is_refused() {
    let test = "a_mariadb_only_comment_after_a_skipped_version_comment_is_refused";
    let Some((url, admin)) = urls(test) else { return };
    let maria = mariadb(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = c.run(1, &["SET @zz_vs_a = 1 /*!99999 ' */ /*M! , @zz_vs_b = 2 */"]).await;
    let refused = matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CommentUnsupported, .. }));
    assert_eq!(refused, maria, "{evs:?}");
    let evs = c.run(2, &["SELECT @zz_vs_a, @zz_vs_b"]).await;
    let want = if maria { [None, None] } else { [Some("1".to_string()), None] };
    assert_eq!(page_of(&evs).1[0], want, "{evs:?}");
}

/// A level that code of the server's may have changed (`EXECUTE`, here without the server
/// reporting it) stays not known past the end of a transaction, until the server reports the
/// session's level again.
#[tokio::test(flavor = "multi_thread")]
async fn a_level_lost_to_code_stays_unknown_until_reported() {
    use datarig_core::driver::Isolation;
    let test = "a_level_lost_to_code_stays_unknown_until_reported";
    let Some(url) = my_url(test) else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = c.run(1, &["SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ"]).await;
    let known = isolation_of(&evs).unwrap_or(Some(Isolation::RepeatableRead));
    assert_eq!(known, Some(Isolation::RepeatableRead), "{evs:?}");
    let prepare = "PREPARE zz_fix1_level FROM 'SET SESSION transaction_isolation = ''SERIALIZABLE'''";
    c.ok(2, &tx_names(&url, prepare).await).await;
    // The server reports no variable from here on.
    c.ok(3, "SET SESSION session_track_system_variables = ''").await;
    let evs = c.run(4, &["EXECUTE zz_fix1_level"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    c.ok(5, "START TRANSACTION").await;
    let evs = c.run(6, &["COMMIT"]).await;
    assert_eq!(isolation_of(&evs), None, "the end of a transaction does not bring it back: {evs:?}");
    c.ok(7, &tx_names(&url, "SET SESSION session_track_system_variables = 'transaction_isolation'").await).await;
    let evs = c.run(8, &["SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "reported again: {evs:?}");
}

/// The metadata session says the mode a new session starts in, then lists the databases, reads
/// the catalog and the key metadata as soon as it connects.
#[tokio::test(flavor = "multi_thread")]
async fn the_metadata_session_reads_the_databases_and_the_catalog() {
    let Some(url) = my_url("the_metadata_session_reads_the_databases_and_the_catalog") else { return };
    let mut c = Conn::start(&url, SessionRole::Meta, false, "metaread");
    let DbEvent::Server(facts) = c.next(15).await else { panic!("what the server is, first") };
    assert!(matches!(c.next(15).await, DbEvent::Encryption(_)), "how its traffic goes, second");
    let lang = c.next(15).await;
    assert!(matches!(lang, DbEvent::Language(Language::Sql(Dialect::MySql(_) | Dialect::MariaDb(_)))), "{lang:?}");
    assert!(matches!(c.next(15).await, DbEvent::Connected));
    // The plan format of the server and the edits it takes (MySQL 8.0.17 on), as its facts say
    // them; on MariaDB its JSON plans and its edits.
    let words = datarig_core::engine::said_words(&facts);
    if mariadb(&url).await {
        assert_eq!(words, Some((Some(ExplainFormat::MariaDbJson), Some(EditFormat::MariaDb))));
    } else {
        let edit = Some(EditFormat::MySql(MySqlEdit { nowait: true }));
        assert_eq!(words, Some((Some(ExplainFormat::MySqlTree), edit)));
    }
    match c.next(15).await {
        DbEvent::Schemas(Ok(s)) => {
            assert!(s.contains(&"shop".to_string()), "{s:?}");
            assert!(
                !s.iter().any(|n| ["mysql", "sys", "information_schema", "performance_schema"].contains(&n.as_str()))
            );
        }
        other => panic!("{other:?}"),
    }
    match c.next(30).await {
        DbEvent::Catalog(Ok(cat)) => {
            let users = cat.relations.iter().find(|r| r.schema == "shop" && r.name == "users").expect("shop.users");
            assert!(!users.is_view);
            assert_eq!(users.columns[0].name, "id");
            // MariaDB keeps an integer's display width in its type.
            let bigint = if mariadb(&url).await { "bigint(20) unsigned" } else { "bigint unsigned" };
            assert_eq!(users.columns[0].type_name, bigint);
            assert!(cat.relations.iter().any(|r| r.name == "order_summary" && r.is_view));
        }
        other => panic!("{other:?}"),
    }
    // Then the key metadata.
    match c.next(30).await {
        DbEvent::Keys(Ok(k)) => assert!(k.marks_by_name("shop", "users", "id").pk),
        other => panic!("{other:?}"),
    }
    c.session.send(DbCommand::LoadObjects { schema: "shop".into() });
    match c.next(15).await {
        DbEvent::Objects { schema, result: Ok(o) } => {
            assert_eq!(schema, "shop");
            // The seed's views, not the `zz_` ones other tests make in `shop` at the same time.
            let views: Vec<&str> = o.views.iter().map(String::as_str).filter(|v| !v.starts_with("zz_")).collect();
            assert!(o.tables.contains(&"events".to_string()) && views == ["order_summary"], "{o:?}");
            let events = o.stats["events"];
            assert!(events.rows.is_some_and(|r| r > 500_000), "an estimate: {events:?}");
            assert!(events.bytes.is_some_and(|b| b > 1 << 20), "{events:?}");
            assert!(!o.stats.contains_key("order_summary"), "a view has no estimates");
        }
        other => panic!("{other:?}"),
    }
    let next = tokio::time::timeout(Duration::from_millis(300), c.rx.recv()).await;
    assert!(next.is_err(), "nothing more: {next:?}");
}

/// A read of the metadata session never queues behind another session's metadata lock (held,
/// or asked for by an `ALTER TABLE` that waits) beyond its lock wait, and never holds up that
/// session: while the reads run, and right after, the server shows no other session waiting
/// for a lock of the metadata session's but the momentary high-priority one of a table's
/// estimates, and the metadata session keeps none ([`watched`]: a sampled guard; with `LOCK
/// TABLES` the other session can wait for nothing, so there the fact is that the lookups did not
/// wait).
#[tokio::test(flavor = "multi_thread")]
async fn lookups_never_queue_behind_a_metadata_lock_nor_hold_one_up() {
    let Some((url, admin)) = urls("lookups_never_queue_behind_a_metadata_lock") else { return };
    let t = numbers(&admin, "lookup", 200_000).await;
    let mut wide = side(&admin).await;
    wide.query_drop(format!("ALTER TABLE {} MODIFY v VARCHAR(200)", t.q())).await.unwrap();
    wide.query_drop(format!("UPDATE {} SET v = REPEAT('x', 200)", t.q())).await.unwrap();
    wide.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, "lookup");
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let mut side_admin = side(&admin).await;
    let meta = only_session(&mut side_admin, SessionRole::Meta, "lookup").await;
    // MariaDB's value is read from the session's set-up, while its history still holds it.
    let early = if is_mariadb(&mut side_admin).await {
        Some(variable_of(&mut side_admin, meta, "lock_wait_timeout").await)
    } else {
        None
    };
    let lookups = |m: &mut Conn| {
        m.session.send(DbCommand::LoadObjects { schema: "shop".into() });
        m.session.send(DbCommand::LoadCatalog);
    };
    // 1. Another session holds `LOCK TABLES … WRITE`, and writes while the lookups run.
    let mut lock = side(&admin).await;
    lock.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let locker = u64::from(lock.id());
    let ((), seen) = watched(&admin, meta, &[locker], &t.name, async {
        lookups(&mut m);
        lock.query_drop(format!("INSERT INTO {} VALUES (999999, 'w')", t.q())).await.unwrap();
        m.wait(|e| matches!(e, DbEvent::Objects { .. }), 10).await;
        m.wait(|e| matches!(e, DbEvent::Catalog(_)), 10).await;
    })
    .await;
    // The locking session holds the strongest lock already: it waits for nothing of ours by
    // construction, and the fact here is that the lookups did not wait for it.
    assert!(seen.queued.is_empty(), "the lookups waited for the locking session: {:?}", seen.queued);
    assert!(seen.held_up.is_empty(), "the locking session waited for the lookups: {:?}", seen.held_up);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    lock.query_drop("UNLOCK TABLES").await.unwrap();
    // 2. A statement holds a shared lock (a held result), and an `ALTER TABLE` waits for it: a
    //    lookup does not queue behind the waiting ALTER beyond its lock wait.
    let mut q = Conn::open(&url, SessionRole::Query, false, "lookup").await;
    let evs = q.run_as(1, &[&format!("SELECT * FROM {}", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let (alter_id, alter) = waiting_alter(&admin, &t.q()).await;
    let ((objects, catalog), seen) = watched(&admin, meta, &[alter_id], &t.name, async {
        lookups(&mut m);
        let objects = m.wait(|e| matches!(e, DbEvent::Objects { .. }), 10).await;
        let catalog = m.wait(|e| matches!(e, DbEvent::Catalog(_)), 10).await;
        (objects, catalog)
    })
    .await;
    // The estimates of the tables (`TABLE_ROWS`, `DATA_LENGTH + INDEX_LENGTH`) may open a table
    // whose statistics the server has not kept, for the moment they are read, with a high-priority
    // shared lock granted past the waiting ALTER (which waits for the held result whatever the
    // lookup does) and gone once it has answered: the only lock of the lookups' the ALTER can be
    // seen behind is that one, never a shared read or write lock or a stronger one.
    assert!(
        seen.held_up.iter().all(|w| w.ends_with(": ours SHARED_HIGH_PRIO GRANTED")),
        "the ALTER waited for a lock of the lookups: {:?}",
        seen.held_up
    );
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    assert!(alter_waits(&mut side_admin, alter_id).await, "the ALTER still waits for the held result");
    // A lookup may wait behind the waiting ALTER, for the session's lock wait only, and then
    // gives up: every wait seen ended `Locked`.
    let wait = match early {
        Some(wait) => wait,
        None => variable_of(&mut side_admin, meta, "lock_wait_timeout").await,
    };
    assert_eq!(wait.as_deref(), Some("2"), "the metadata session's lock wait");
    let locked = [&objects, &catalog]
        .iter()
        .filter(|ev| {
            matches!(ev, DbEvent::Objects { result: Err(DbError::Locked), .. } | DbEvent::Catalog(Err(DbError::Locked)))
        })
        .count();
    for ev in [&objects, &catalog] {
        match ev {
            DbEvent::Objects { result: Err(e), .. } | DbEvent::Catalog(Err(e)) => {
                assert_eq!(*e, DbError::Locked, "{ev:?}")
            }
            _ => {}
        }
    }
    assert!(seen.queued.is_empty() || locked > 0, "a lookup waited and was answered: {:?}", seen.queued);
    // The ALTER goes through once the held result is stopped: the lookups held nothing up (the
    // limit only guards against a hang).
    let t1 = Instant::now();
    q.session.send(DbCommand::ClosePortal { id: 1 });
    q.ok(2, "SELECT 1").await;
    let r = alter.await.unwrap();
    assert!(r.is_ok(), "{r:?}");
    assert!(t1.elapsed() < Duration::from_secs(10), "{:?}", t1.elapsed());
}

/// A table whose name holds braces as the metadata statements write their own places
/// (`{table}`, `{schema}`), a quote, a backtick, blanks and parentheses is read by its name: its
/// order keys and its structure. A schema and a table named like those places that do not exist
/// are not found.
#[tokio::test(flavor = "multi_thread")]
async fn order_keys_of_a_table_named_with_braces() {
    let Some((url, admin)) = urls("order_keys_of_a_table_named_with_braces") else { return };
    let name = format!("zz_it_{{table}}{{schema}} o'k `q` (x)_{}", std::process::id());
    let quoted = format!("shop.`{}`", name.replace('`', "``"));
    let _guard = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {quoted}") };
    let mut c = side(&admin).await;
    c.query_drop(format!("DROP TABLE IF EXISTS {quoted}")).await.unwrap();
    c.query_drop(format!("CREATE TABLE {quoted} (id INT PRIMARY KEY, v INT NOT NULL UNIQUE)")).await.unwrap();
    c.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, "bracenames");
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    assert_eq!((keys.primary_key, keys.unique_not_null), (vec!["id".to_string()], vec![vec!["v".to_string()]]));
    m.session.send(DbCommand::LoadStructure { schema: "shop".into(), table: name.clone() });
    let DbEvent::Structure { result, .. } = m.wait(|e| matches!(e, DbEvent::Structure { .. }), 10).await else {
        unreachable!()
    };
    let st = result.expect("the structure");
    assert_eq!(st.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    m.session.send(DbCommand::LoadTableKeys { id: 2, schema: "{table}".into(), table: "{schema}".into() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 2, .. }), 10).await else {
        unreachable!()
    };
    assert_eq!(result, Err(DbError::NotFound));
}

/// MariaDB's JSON column is a `LONGTEXT` with a check of its own at the column's level, whose
/// clause is `json_valid` of the column as the server writes it: the keys read marks that column,
/// and only it (not a check that does more, nor a table's check). MySQL's JSON is a type of its
/// own: nothing is marked there. The profile's key catalogue marks the same columns.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_reports_a_json_columns_check() {
    let Some((url, admin)) = urls("mariadb_reports_a_json_columns_check") else { return };
    let name = format!("zz_it_json_{}", std::process::id());
    let quoted = format!("shop.`{name}`");
    let _guard = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {quoted}") };
    let mut c = side(&admin).await;
    let maria = is_mariadb(&mut c).await;
    c.query_drop(format!("DROP TABLE IF EXISTS {quoted}")).await.unwrap();
    c.query_drop(format!(
        "CREATE TABLE {quoted} (id INT PRIMARY KEY, doc JSON, `a``b` JSON, \
         more LONGTEXT CHECK (json_valid(more) AND json_length(more) > 0), plain LONGTEXT, \
         CONSTRAINT zz_plain CHECK (json_valid(plain)))"
    ))
    .await
    .unwrap();
    if maria {
        // The server's own words for the checks, which the read matches exactly.
        let checks: Vec<(String, String, String)> = c
            .exec(
                "SELECT CONSTRAINT_NAME, LEVEL, CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS \
                 WHERE CONSTRAINT_SCHEMA = 'shop' AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME",
                (name.clone(),),
            )
            .await
            .unwrap();
        let want = [
            ("a`b", "Column", "json_valid(`a``b`)"),
            ("doc", "Column", "json_valid(`doc`)"),
            ("more", "Column", "json_valid(`more`) and json_length(`more`) > 0"),
            ("zz_plain", "Table", "json_valid(`plain`)"),
        ];
        assert_eq!(checks, want.map(|(n, l, c)| (n.to_string(), l.to_string(), c.to_string())));
    }
    c.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, "jsoncheck");
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    let marked: Vec<(String, bool)> =
        keys.columns.expect("the columns").into_iter().map(|c| (c.name, c.json)).collect();
    let want = [("id", false), ("doc", maria), ("a`b", maria), ("more", false), ("plain", false)];
    assert_eq!(marked, want.map(|(n, j)| (n.to_string(), j)));
    // The profile's key catalogue marks the same columns, and a console result's columns name
    // them: the result's JSON column is JSON outside table tabs too.
    m.session.send(DbCommand::LoadKeys);
    let DbEvent::Keys(catalogue) = m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await else { unreachable!() };
    let catalogue = catalogue.expect("the key catalogue");
    let mut q = Conn::start(&url, SessionRole::Query, false, "jsoncheck");
    q.wait(|e| matches!(e, DbEvent::Connected), 15).await;
    let evs = q.run(1, &[&format!("SELECT id, doc, `a``b`, more, plain FROM {quoted}")]).await;
    let (cols, _, _) = page_of(&evs);
    let result: Vec<(String, bool)> =
        cols.iter().map(|c| (c.name.clone(), catalogue.json(c.origin.as_ref()))).collect();
    assert_eq!(result, want.map(|(n, j)| (n.to_string(), j)));
    let doc = if maria { ValueKind::Text } else { ValueKind::Json };
    assert_eq!(cols[1].kind, doc, "{cols:?}");
}

/// A column `SELECT *` leaves out (MySQL 8.0.23+ and MariaDB `INVISIBLE`): the server says so in
/// `EXTRA`, and both the structure read and the keys read mark it, and only it. `SELECT *` still
/// leaves it out: datarig reads no other rows.
#[tokio::test(flavor = "multi_thread")]
async fn invisible_columns_are_marked_by_the_structure_and_the_keys() {
    let Some((url, admin)) = urls("invisible_columns_are_marked_by_the_structure_and_the_keys") else { return };
    let name = format!("zz_it_invisible_{}", std::process::id());
    let quoted = format!("shop.`{name}`");
    let _guard = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {quoted}") };
    let mut c = side(&admin).await;
    c.query_drop(format!("DROP TABLE IF EXISTS {quoted}")).await.unwrap();
    c.query_drop(format!(
        "CREATE TABLE {quoted} (id INT AUTO_INCREMENT PRIMARY KEY, secret INT INVISIBLE, \
         note VARCHAR(10) DEFAULT 'x' INVISIBLE, plain INT)"
    ))
    .await
    .unwrap();
    // The server's own words.
    let extra: Vec<(String, String)> = c
        .exec(
            "SELECT COLUMN_NAME, EXTRA FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = 'shop' AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (name.clone(),),
        )
        .await
        .unwrap();
    let invisible = |e: &str| e.split([' ', ',']).any(|w| w == "INVISIBLE");
    let marked: Vec<(&str, bool)> = extra.iter().map(|(n, e)| (n.as_str(), invisible(e))).collect();
    assert_eq!(marked, [("id", false), ("secret", true), ("note", true), ("plain", false)], "{extra:?}");
    c.query_drop(format!("INSERT INTO {quoted} (secret, plain) VALUES (7, 8)")).await.unwrap();
    let star: Vec<mysql_async::Row> = c.query(format!("SELECT * FROM {quoted}")).await.unwrap();
    assert_eq!(star[0].columns_ref().iter().map(|c| c.name_str().into_owned()).collect::<Vec<_>>(), ["id", "plain"]);
    c.disconnect().await.unwrap();

    let want = [("id", false), ("secret", true), ("note", true), ("plain", false)].map(|(n, i)| (n.to_string(), i));
    let mut m = Conn::start(&url, SessionRole::Meta, false, "invisible");
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    m.session.send(DbCommand::LoadStructure { schema: "shop".into(), table: name.clone() });
    let DbEvent::Structure { result, .. } = m.wait(|e| matches!(e, DbEvent::Structure { .. }), 10).await else {
        unreachable!()
    };
    let columns = result.expect("the structure").columns;
    let structure: Vec<(String, bool)> = columns.into_iter().map(|c| (c.name, c.invisible)).collect();
    assert_eq!(structure, want);
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys: Vec<(String, bool)> =
        result.expect("the keys").columns.expect("the columns").into_iter().map(|c| (c.name, c.invisible)).collect();
    assert_eq!(keys, want);
}

/// The keys of a table for a total order come from the data dictionary without opening the
/// table: while another session holds `LOCK TABLES … WRITE` on it, and while an `ALTER TABLE`
/// waits for a held result of it, the read answers with the keys (never `Locked`), waits for
/// neither, holds up neither (no lock of the metadata session's is waited for, not even a
/// momentary one) and keeps no metadata lock.
#[tokio::test(flavor = "multi_thread")]
async fn order_keys_are_read_without_a_metadata_lock() {
    use datarig_core::driver::keys::OrderKeys;
    let Some((url, admin)) = urls("order_keys_are_read_without_a_metadata_lock") else { return };
    let t = numbers(&admin, "okeys", 200_000).await;
    let mut wide = side(&admin).await;
    // MariaDB's server takes a result of short rows into its buffers whole, and its statement
    // ends: there the rows are made wide enough that a held result is held.
    let (width, pad) = if is_mariadb(&mut wide).await { (240, 200) } else { (40, 0) };
    wide.query_drop(format!(
        "ALTER TABLE {} MODIFY v VARCHAR({width}) NOT NULL, ADD UNIQUE KEY uv (v), ADD COLUMN nick INT NULL UNIQUE",
        t.q()
    ))
    .await
    .unwrap();
    if pad > 0 {
        wide.query_drop(format!("UPDATE {} SET v = CONCAT(v, REPEAT('x', {pad}))", t.q())).await.unwrap();
    }
    wide.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, "okeys");
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let mut side_admin = side(&admin).await;
    let meta = only_session(&mut side_admin, SessionRole::Meta, "okeys").await;
    let want =
        OrderKeys { primary_key: vec!["id".into()], unique_not_null: vec![vec!["v".into()]], ..OrderKeys::default() };
    // The table's columns, read with the keys: the same whatever holds the table. MariaDB keeps
    // an integer's display width in its type.
    let int = if is_mariadb(&mut side_admin).await { "int(11)" } else { "int" };
    let columns = vec![
        ("id".to_string(), int.to_string(), true, true),
        ("v".to_string(), format!("varchar({width})"), true, false),
        ("nick".to_string(), int.to_string(), false, false),
    ];
    let described = |k: &OrderKeys| -> Vec<(String, String, bool, bool)> {
        let cols = k.columns.as_ref().expect("the columns are known");
        cols.iter().map(|c| (c.name.clone(), c.type_name.clone(), c.not_null, c.primary_key)).collect()
    };
    let mut n = 0;
    let mut ask = |m: &mut Conn| {
        n += 1;
        m.session.send(DbCommand::LoadTableKeys { id: n, schema: "shop".into(), table: t.name.clone() });
        n
    };
    let keys_of = |ev: DbEvent| match ev {
        DbEvent::TableKeys { result, .. } => result.map(|k| {
            assert_eq!(described(&k), columns);
            OrderKeys { columns: None, ..k }
        }),
        ev => panic!("{ev:?}"),
    };
    let id = ask(&mut m);
    let ev = m.wait(|e| matches!(e, DbEvent::TableKeys { id: i, .. } if *i == id), 10).await;
    assert_eq!(keys_of(ev), Ok(want.clone()));
    // 1. Another session holds `LOCK TABLES … WRITE`, and writes while the read runs.
    let mut lock = side(&admin).await;
    lock.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let locker = u64::from(lock.id());
    let t0 = Instant::now();
    let (ev, seen) = watched(&admin, meta, &[locker], &t.name, async {
        let id = ask(&mut m);
        lock.query_drop(format!("INSERT INTO {} (id, v) VALUES (999999, 'w')", t.q())).await.unwrap();
        m.wait(|e| matches!(e, DbEvent::TableKeys { id: i, .. } if *i == id), 10).await
    })
    .await;
    assert_eq!(keys_of(ev), Ok(want.clone()), "read past the held lock");
    assert!(t0.elapsed() < Duration::from_secs(2), "at once: {:?}", t0.elapsed());
    assert!(seen.queued.is_empty(), "the read waited for the locking session: {:?}", seen.queued);
    assert!(seen.held_up.is_empty(), "the locking session waited for the read: {:?}", seen.held_up);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    lock.query_drop("UNLOCK TABLES").await.unwrap();
    // 2. A held result, and an `ALTER TABLE` waiting for it.
    let mut q = Conn::open(&url, SessionRole::Query, false, "okeys").await;
    let evs = q.run_as(1, &[&format!("SELECT * FROM {}", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let (alter_id, alter) = waiting_alter(&admin, &t.q()).await;
    let t0 = Instant::now();
    let (ev, seen) = watched(&admin, meta, &[alter_id], &t.name, async {
        let id = ask(&mut m);
        m.wait(|e| matches!(e, DbEvent::TableKeys { id: i, .. } if *i == id), 10).await
    })
    .await;
    assert_eq!(keys_of(ev), Ok(want), "not queued behind the waiting ALTER");
    assert!(t0.elapsed() < Duration::from_secs(2), "at once: {:?}", t0.elapsed());
    assert!(seen.queued.is_empty(), "the read waited: {:?}", seen.queued);
    assert!(seen.held_up.is_empty(), "the ALTER waited for a lock of the read: {:?}", seen.held_up);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    assert!(alter_waits(&mut side_admin, alter_id).await, "the ALTER still waits for the held result");
    q.session.send(DbCommand::ClosePortal { id: 1 });
    q.ok(2, "SELECT 1").await;
    assert!(alter.await.unwrap().is_ok());
    // No such table: not found, never "no key".
    m.session.send(DbCommand::LoadTableKeys { id: 99, schema: "shop".into(), table: "zz_it_no_such_table".into() });
    let ev = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 99, .. }), 10).await;
    assert_eq!(keys_of(ev), Err(DbError::NotFound));
}

/// The keys read of one table (a table tab opening) opens no other table of the server: each
/// catalog table it reads is filtered by the names as literals. On MariaDB, which has no data
/// dictionary, a catalog table filtered by another's row is read by opening every table; one so
/// opened could also make the read wait on that table's lock. The tables are in a database of
/// the test's own that only an account of its own may see, read by a metadata session of that
/// account: the other tests of this binary run at the same time, and on MariaDB a session of
/// theirs opens every table its account may see when it reads the catalog.
#[tokio::test(flavor = "multi_thread")]
async fn the_table_keys_read_opens_no_other_table() {
    let test = "the_table_keys_read_opens_no_other_table";
    let Some((url, admin)) = urls(test) else { return };
    let alone = WHOLE_SERVER_CATALOG.lock().await;
    let db = run_database("keysother");
    let _db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    let account = Account::make(&admin, "keysother", "BY 'pw'").await.unwrap();
    let mut side_admin = side(&admin).await;
    for sql in [
        format!("CREATE DATABASE {db}"),
        format!(
            "CREATE TABLE {db}.target (id INT PRIMARY KEY, email VARCHAR(40) NOT NULL UNIQUE, nick VARCHAR(40) UNIQUE)"
        ),
        format!("CREATE TABLE {db}.other (id INT PRIMARY KEY, v VARCHAR(40))"),
        format!("INSERT INTO {db}.other VALUES (1, 'row 1')"),
        format!("GRANT SELECT ON {db}.* TO '{}'@'%'", account.name),
    ] {
        side_admin.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut g = Conn::start(&as_user(&url, &account.name, "pw"), SessionRole::Meta, false, "keysother");
    // Its own start reads the catalog and the keys of what it may see, both tables too.
    g.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    g.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    side_admin.query_drop(format!("FLUSH TABLES {db}.other")).await.unwrap();
    assert!(!is_open(&mut side_admin, &db, "other").await, "flushed");
    g.session.send(DbCommand::LoadTableKeys { id: 1, schema: db.clone(), table: "target".into() });
    let DbEvent::TableKeys { result, .. } = g.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    assert_eq!(keys.primary_key, ["id"]);
    assert_eq!(keys.unique_not_null, vec![vec!["email".to_string()]], "a NOT NULL unique key only");
    assert!(!is_open(&mut side_admin, &db, "other").await, "the keys read opened another table");
    side_admin.disconnect().await.unwrap();
    drop(alone);
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_set_up_on_the_server_by_role_and_policy() {
    let Some((url, admin)) = urls("sessions_are_set_up_on_the_server_by_role_and_policy") else { return };
    let mut admin = side(&admin).await;
    // The limit of a statement: MySQL's in milliseconds, MariaDB's in seconds.
    let (timeout, meta_timeout) = if is_mariadb(&mut admin).await {
        ("max_statement_time", "10.000000")
    } else {
        ("max_execution_time", "10000")
    };
    for (role, read_only, ro, limit) in [
        (SessionRole::Query, false, "OFF", (PAGE + 1).to_string()),
        (SessionRole::Query, true, "ON", (PAGE + 1).to_string()),
        (SessionRole::Meta, false, "ON", "18446744073709551615".to_string()),
    ] {
        let mut c = Conn::open(&url, role, read_only, "sessions_are_set_up_on_the_server_by_role_and_policy").await;
        // The metadata session reads at once: its variables are looked at once it is idle, after
        // its last read at connect (the keys). While a session reads `information_schema`, the
        // server shows its `character_set_client` and `character_set_connection` as the views'
        // own (`utf8mb3`), not the session's.
        if role == SessionRole::Meta {
            c.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
        }
        let id = only_session(&mut admin, role, "sessions_are_set_up_on_the_server_by_role_and_policy").await;
        let mut vars = std::collections::HashMap::new();
        let read_only_name = tx_names(&url, "transaction_read_only").await;
        for name in [
            read_only_name.as_str(),
            "sql_select_limit",
            "character_set_client",
            "character_set_connection",
            "character_set_results",
            "lock_wait_timeout",
            timeout,
            "sql_quote_show_create",
        ] {
            vars.insert(name, variable_of(&mut admin, id, name).await.unwrap_or_default());
        }
        let what = format!("{role:?} read_only={read_only}");
        assert_eq!(vars[read_only_name.as_str()], ro, "{what}");
        assert_eq!(vars["sql_select_limit"], limit, "{what}");
        for name in ["character_set_client", "character_set_connection", "character_set_results"] {
            assert_eq!(vars[name], "utf8mb4", "{what}: {name}");
        }
        let meta = role == SessionRole::Meta;
        assert_eq!(vars["lock_wait_timeout"] == "2", meta, "{what}");
        assert_eq!(vars[timeout] == meta_timeout, meta, "{what}");
        // `SHOW CREATE …` quotes every name on the metadata session, whatever the server's default.
        if meta {
            assert_eq!(vars["sql_quote_show_create"], "ON", "{what}");
        }
        drop(c);
        // Closed: the connection goes.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sessions_of(&mut admin, role, "sessions_are_set_up_on_the_server_by_role_and_policy").await.is_empty() {
            assert!(Instant::now() < deadline, "{what}: still connected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    admin.disconnect().await.unwrap();
}

/// The statements test `test`'s session `id` ran, as the server recorded them
/// (`events_statements_history`, its last ten), oldest first. The server records a statement
/// after it answered it: an empty history is asked again for a while. A command that is no
/// statement (a ping, a change of database) has no text there: it is `(no text)`.
async fn statements_of(admin: &mut mysql_async::Conn, id: u64) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ran: Vec<Option<String>> = admin
            .exec(
                "SELECT h.SQL_TEXT FROM performance_schema.events_statements_history h \
                 JOIN performance_schema.threads t ON t.THREAD_ID = h.THREAD_ID \
                 WHERE t.PROCESSLIST_ID = ? ORDER BY h.EVENT_ID",
                (id,),
            )
            .await
            .expect("events_statements_history reads");
        let ran: Vec<String> = ran.into_iter().map(|t| t.unwrap_or_else(|| "(no text)".into())).collect();
        if !ran.is_empty() || Instant::now() > deadline {
            return ran;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_set_up_in_one_statement() {
    let Some((url, admin)) = urls("a_session_is_set_up_in_one_statement") else { return };
    let mut admin = side(&admin).await;
    for role in [SessionRole::Query, SessionRole::Meta] {
        let mut c = Conn::open(&url, role, true, "a_session_is_set_up_in_one_statement").await;
        if role == SessionRole::Meta {
            // Its reads at connect, the last being the keys, are in the history before it is read.
            c.wait(|e| matches!(e, DbEvent::Keys(_)), 15).await;
        }
        let id = only_session(&mut admin, role, "a_session_is_set_up_in_one_statement").await;
        // The server's own version line read first, before anything that depends on the engine
        // runs, then the settings in one `SET`. The
        // server's answer to it said the session's values: none is asked after it (the metadata
        // session goes on to its own reads: the databases, the catalog, the keys, which read the
        // server's own `@@lower_case_table_names` and `@@system_time_zone`).
        let ran = statements_of(&mut admin, id).await;
        assert_eq!(ran[0], "SELECT VERSION() LIMIT 1", "{ran:?}");
        assert!(ran[1].starts_with("SET NAMES utf8mb4, SESSION session_track_system_variables"), "{ran:?}");
        assert!(ran[2..].iter().all(|s| !s.contains("@@SESSION")), "{role:?}: {ran:?}");
        if role == SessionRole::Query {
            // The session reads its own id and where the server lists its marker once, after
            // the `SET` (MariaDB's ids are wider than its handshake's 32 bits).
            assert_eq!(ran.len(), 3, "{ran:?}");
            assert!(
                ran[2].starts_with(
                    "SELECT CONNECTION_ID(), (SELECT IF(COUNT(*) = 1, MIN(PROCESSLIST_ID), NULL) \
                     FROM performance_schema.session_account_connect_attrs"
                ),
                "{ran:?}"
            );
        }
    }
    admin.disconnect().await.unwrap();
}

/// What the client asks for at login, held against the server: one request runs one statement.
#[tokio::test(flavor = "multi_thread")]
async fn one_request_never_runs_two_statements() {
    let Some(url) = my_url("one_request_never_runs_two_statements") else { return };
    let d = datarig_core::profile::dsn::parse(&url).unwrap();
    let opts = mysql_async::OptsBuilder::default()
        .user(Some(d.user.clone()))
        .pass(d.password.clone())
        .db_name(Some(d.database.clone()))
        .prefer_socket(false);
    let stream = tokio::net::TcpStream::connect((d.host.as_str(), d.port.unwrap_or(3306))).await.unwrap();
    let mut c = mysql_async::Conn::connect_with_stream(opts, Box::new(stream)).await.unwrap();
    match c.query_drop("SELECT 1; SELECT 2").await {
        Err(mysql_async::Error::Server(e)) => assert_eq!(e.code, 1064, "{e}"),
        other => panic!("{other:?}"),
    }
    c.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_asks_for_one() {
    let Some(url) = my_url("a_wrong_password_asks_for_one") else { return };
    let mut c = Conn::start(
        &as_user(&url, "datarig", "not-the-password"),
        SessionRole::Meta,
        false,
        "a_wrong_password_asks_for_one",
    );
    match c.next(15).await {
        DbEvent::ConnectFailed { error: DbError::AccessDenied(m), auth: true } => {
            assert!(m.starts_with("ERROR 1045 (28000): "), "{m}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_database_fails_without_asking_for_a_password() {
    let Some(url) = my_url("an_unknown_database_fails_without_asking_for_a_password") else { return };
    let mut c = Conn::start(
        &in_database(&url, "zz_it_no_such_database"),
        SessionRole::Meta,
        false,
        "an_unknown_database_fails_without_asking_for_a_password",
    );
    match c.next(15).await {
        // A user without privileges on it hears "access denied" (1044), not "unknown" (1049).
        DbEvent::ConnectFailed { error: DbError::Server(m), auth: false } => {
            assert!(m.starts_with("ERROR 1049 (42000): ") || m.starts_with("ERROR 1044 (42000): "), "{m}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_may_start_without_a_database() {
    let Some(url) = my_url("a_session_may_start_without_a_database") else { return };
    let mut c =
        Conn::start(&in_database(&url, ""), SessionRole::Query, false, "a_session_may_start_without_a_database");
    assert!(matches!(c.next(15).await, DbEvent::Server(_)), "what the server is, first");
    assert!(matches!(c.next(15).await, DbEvent::Encryption(_)), "how its traffic goes, second");
    assert!(matches!(c.next(15).await, DbEvent::Isolation(_)), "its level, before it is connected");
    assert!(matches!(c.next(15).await, DbEvent::Language(_)), "its language, before it is connected");
    assert!(matches!(c.next(15).await, DbEvent::Connected));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_test_connection_says_the_server_version() {
    let Some(url) = my_url("a_test_connection_says_the_server_version") else { return };
    let info = MyDriver.ping(&profile(&url), Duration::from_secs(10), dialer()).await.expect("the server answers");
    let mut probe = side(&url).await;
    let version: String = probe.query_first("SELECT VERSION()").await.unwrap().unwrap();
    probe.disconnect().await.unwrap();
    assert_eq!(info.server_version, version);
    let bad = MyDriver.ping(&profile(&as_user(&url, "datarig", "nope")), Duration::from_secs(10), dialer()).await;
    assert!(matches!(bad, Err(PingError::Failed(DbError::AccessDenied(m))) if m.starts_with("ERROR 1045")));
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_and_test_connections_go_through_a_dialer() {
    let Some(url) = my_url("sessions_and_test_connections_go_through_a_dialer") else { return };
    let d = Arc::new(TcpDialer::default());
    let via = Some(DialerRef(d.clone() as Arc<dyn Dialer>));
    let (tx, mut rx) = unbounded_channel();
    let _s = MyDriver.connect(
        &profile(&url),
        SessionRole::Query,
        opts(SessionRole::Query, "dialer").dialer(via.clone()),
        tx,
    );
    let first = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.unwrap();
    assert!(matches!(first, Some(DbEvent::Server(_))), "{first:?}");
    let next = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.unwrap();
    assert!(matches!(next, Some(DbEvent::Encryption(_))), "{next:?}");
    let next = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.unwrap();
    assert!(matches!(next, Some(DbEvent::Isolation(_))), "{next:?}");
    let next = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.unwrap();
    assert!(matches!(next, Some(DbEvent::Language(_))), "{next:?}");
    let next = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.unwrap();
    assert!(matches!(next, Some(DbEvent::Connected)), "{next:?}");
    MyDriver.ping(&profile(&url), Duration::from_secs(10), via).await.expect("the server answers");
    assert_eq!(d.dials.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_the_server_ends_is_lost_at_once() {
    let Some((url, admin)) = urls("a_connection_the_server_ends_is_lost_at_once") else { return };
    let mut admin = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Meta, false, "a_connection_the_server_ends_is_lost_at_once").await;
    let id = only_session(&mut admin, SessionRole::Meta, "a_connection_the_server_ends_is_lost_at_once").await;
    admin.query_drop(format!("KILL {id}")).await.unwrap();
    // Idle, nothing asked: the session sees the end itself (after what it read at connect).
    c.wait(|e| matches!(e, DbEvent::Lost { .. }), 10).await;
    admin.disconnect().await.unwrap();
}

/// An account `zz_it_<what>_<pid>` with password `pw`, made with `identified` (`WITH
/// caching_sha2_password BY 'pw'`), dropped with the guard; `None` when the server refuses to
/// make it (a plugin it does not load).
struct Account {
    admin: String,
    name: String,
}

impl Account {
    async fn make(admin: &str, what: &str, identified: &str) -> Result<Account, mysql_async::Error> {
        let name = format!("zz_it_{what}_{}", std::process::id());
        let mut c = side(admin).await;
        c.query_drop(format!("DROP USER IF EXISTS '{name}'@'%'")).await?;
        c.query_drop(format!("CREATE USER '{name}'@'%' IDENTIFIED {identified}")).await?;
        // Dropped with the guard from here on, also when the grant fails.
        let account = Account { admin: admin.to_string(), name };
        c.query_drop(format!("GRANT SELECT ON shop.* TO '{}'@'%'", account.name)).await?;
        c.disconnect().await?;
        Ok(account)
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        drop_or_warn(&self.admin, &format!("DROP USER IF EXISTS '{}'@'%'", self.name));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn caching_sha2_logs_in_on_a_plain_connection_first_and_cached() {
    let Some((url, admin)) = urls("caching_sha2_logs_in_on_a_plain_connection_first_and_cached") else { return };
    if mariadb(&admin).await {
        // MariaDB has no caching_sha2_password: its own form of the statement (`BY` after a
        // plugin is a syntax error there) is refused with the error naming the plugin (1524,
        // ER_PLUGIN_IS_NOT_LOADED), and any other error fails.
        let made = Account::make(&admin, "sha2", "WITH caching_sha2_password AS 'pw'").await;
        assert!(
            matches!(&made, Err(mysql_async::Error::Server(e))
                if e.code == 1524 && e.message.contains("caching_sha2_password")),
            "{:?}",
            made.as_ref().err()
        );
        not_on_mariadb("caching_sha2_logs_in_on_a_plain_connection_first_and_cached", NO_SHA2);
        return;
    }
    let account = Account::make(&admin, "sha2", "WITH caching_sha2_password BY 'pw'").await.unwrap();
    // A new account is not in the server's cache: the first login sends the password, which
    // over a plain connection (TLS off, as by default here) goes encrypted with the server's
    // public key, and over TLS inside TLS (this machine); the second is answered from the cache.
    for _ in 0..2 {
        let c = Conn::open(
            &as_user(&url, &account.name, "pw"),
            SessionRole::Meta,
            false,
            "caching_sha2_logs_in_on_a_plain_connection_first_and_cached",
        )
        .await;
        drop(c);
    }
    let mut c = Conn::start(
        &as_user(&url, &account.name, "wrong"),
        SessionRole::Meta,
        false,
        "caching_sha2_logs_in_on_a_plain_connection_first_and_cached",
    );
    assert!(matches!(c.next(15).await, DbEvent::ConnectFailed { auth: true, .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_native_password_logs_in_where_the_server_has_it() {
    let Some((url, admin)) = urls("mysql_native_password_logs_in_where_the_server_has_it") else { return };
    // MariaDB names the plugin with `VIA`.
    let identified = if mariadb(&admin).await {
        "VIA mysql_native_password USING PASSWORD('pw')"
    } else {
        "WITH mysql_native_password BY 'pw'"
    };
    let account = match Account::make(&admin, "native", identified).await {
        Ok(a) => a,
        // MySQL 8.4 loads it only when asked (`--mysql-native-password=ON`); 9.x has none.
        Err(mysql_async::Error::Server(e)) if e.code == 1524 => {
            let _ = writeln!(std::io::stderr(), "SKIPPED mysql_native_password: the server does not load it");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let c = Conn::open(
        &as_user(&url, &account.name, "pw"),
        SessionRole::Meta,
        false,
        "mysql_native_password_logs_in_where_the_server_has_it",
    )
    .await;
    drop(c);
}

/// A file with `text` in a directory of this test's own; returns its path.
fn temp_file(name: &str, text: &str) -> String {
    let dir = std::env::temp_dir().join(format!("datarig-it-mysql-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.to_string_lossy().into_owned()
}

/// A 2048-bit RSA public key that is not the server's.
const OTHER_KEY: &str = "-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAs7uesYv+jCjfQLX/mnir
NMpG8TBaLvuQ1Fgv3j/4ipvicNTp+Ft9h7uAdntx//JbZOFe1iu/0IhP/r77pbYQ
LwJSvozvsJ3AJW/J7ZMTLJ5c4RfciGUUz2ec7W6FKVNDqhASZmXSNhgAiEx7nEFM
MEhuntdG/HpqvDebbleNmJlGJwpfDiGmeteYQTAv/3I965LS4njdMkV2asMPN5JV
+v6visukUX0tlXxm/kaKMQBgyt369mAVCfQG9nRCgsQu1pmS4jZS573aCCFkv5Ql
V9BJoVLx22kBsyDRsu9XjrotHMQNZ16kiw4Pz8IERxgau+7hzMOY40CLaaq0Gac0
twIDAQAB
-----END PUBLIC KEY-----
";

/// The first login of a new account (not in the server's cache) with the server's public key
/// in the profile: the password goes encrypted with that key. With another key the server
/// cannot read it and refuses the login.
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_server_key_encrypts_the_first_login() {
    let test = "a_pinned_server_key_encrypts_the_first_login";
    let Some((url, admin)) = urls(test) else { return };
    let mut probe = side(&admin).await;
    let key: Option<(String, String)> =
        probe.query_first("SHOW STATUS LIKE 'Caching_sha2_password_rsa_public_key'").await.unwrap();
    probe.disconnect().await.unwrap();
    if mariadb(&admin).await {
        assert_eq!(key, None, "MariaDB has no caching_sha2_password key");
        not_on_mariadb(test, NO_SHA2);
        return;
    }
    let server_key = temp_file("server.pem", &key.expect("the server's public key").1);
    let other_key = temp_file("other.pem", OTHER_KEY);
    let start = |user: &str, key: &str| {
        // A pinned key is for an unencrypted login (over TLS the password goes inside TLS).
        let cfg = ConnectionConfig {
            server_public_key_file: Some(key.to_string()),
            sslmode: "DISABLED".into(),
            ..profile(&as_user(&url, user, "pw"))
        };
        let (tx, rx) = unbounded_channel();
        let session = MyDriver.connect(&cfg, SessionRole::Meta, opts(SessionRole::Meta, test), tx);
        Conn { session, rx }
    };
    let pinned = Account::make(&admin, "pin", "WITH caching_sha2_password BY 'pw'").await.unwrap();
    start(&pinned.name, &server_key).wait(|e| matches!(e, DbEvent::Connected), 15).await;
    let other = Account::make(&admin, "pinx", "WITH caching_sha2_password BY 'pw'").await.unwrap();
    match start(&other.name, &other_key).next(15).await {
        DbEvent::ConnectFailed { error: DbError::AccessDenied(m), auth: true } => assert!(m.contains("1045"), "{m}"),
        other => panic!("{other:?}"),
    }
}

// ── statements ─────────────────────────────────────────────────────────────

/// A table `shop.zz_it_<name>_<pid>` made on a side connection (`ddl`, with `{t}` for its
/// name), dropped with the guard, also when the test fails.
struct Table {
    url: String,
    name: String,
}

impl Table {
    async fn make(url: &str, name: &str, ddl: &[&str]) -> Table {
        let name = format!("zz_it_{name}_{}", std::process::id());
        let mut c = side(url).await;
        c.query_drop(format!("DROP TABLE IF EXISTS shop.{name}")).await.unwrap();
        let t = Table { url: url.to_string(), name };
        for sql in ddl {
            c.query_drop(sql.replace("{t}", &format!("shop.{}", t.name))).await.unwrap();
        }
        c.disconnect().await.unwrap();
        t
    }

    /// `shop.<name>`.
    fn q(&self) -> String {
        format!("shop.{}", self.name)
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        drop_or_warn(&self.url, &format!("DROP TABLE IF EXISTS shop.{}", self.name));
    }
}

/// A statement run from the side when the guard goes, whatever the test did (a panic too): the
/// drop of what the test made.
struct Cleanup {
    url: String,
    sql: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        drop_or_warn(&self.url, &self.sql);
    }
}
/// A database of this run's own, `zz_it_<what>_<pid>_<n>` (`n` counts the names made in this
/// process): no earlier run or other test has one of that name, so it is made with no drop
/// before it and dropped only when the test ends.
fn run_database(what: &str) -> String {
    static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    format!("zz_it_{what}_{}_{}", std::process::id(), MADE.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
}

/// Ends test `test`'s own sessions (`KILL` of the connections whose program name carries its
/// tag) when it ends, also when an assertion panics: a statement it left running goes with them
/// (and the cleanup after it does not wait behind its locks).
struct EndSessions {
    admin: String,
    test: &'static str,
}

impl Drop for EndSessions {
    fn drop(&mut self) {
        // The test's own tag, or one of its parts' (`<test>_<part>`).
        let tag = tag(self.test).replace('_', "\\_");
        let (admin, pattern) = (self.admin.clone(), format!("datarig-%-{tag}"));
        let parts = format!("{pattern}\\_%");
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let mut c = side(&admin).await;
                let ids: Vec<u64> = c
                    .exec(
                        "SELECT PROCESSLIST_ID FROM performance_schema.session_connect_attrs \
                         WHERE ATTR_NAME = 'program_name' AND (ATTR_VALUE LIKE ? OR ATTR_VALUE LIKE ?)",
                        (pattern, parts),
                    )
                    .await
                    .unwrap_or_default();
                for id in ids {
                    let _ = c.query_drop(format!("KILL {id}")).await;
                }
                let _ = c.disconnect().await;
            });
        })
        .join();
    }
}

/// A table of `n` rows (`id` 1..=n, `v` text), `n` under 1,000,000 (made from a cross join, so
/// no recursion goes past the server's `cte_max_recursion_depth`).
async fn numbers(url: &str, name: &str, n: u32) -> Table {
    let fill = format!(
        "INSERT INTO {{t}} (id, v) WITH RECURSIVE d (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM d WHERE i < 99) \
         SELECT g.n, CONCAT('row ', g.n) FROM (SELECT a.i + b.i * 100 + c.i * 10000 + 1 AS n FROM d a, d b, d c) g \
         WHERE g.n <= {n}"
    );
    Table::make(url, name, &["CREATE TABLE {t} (id INT PRIMARY KEY, v VARCHAR(40))", &fill]).await
}

fn page_of(evs: &[DbEvent]) -> (&Vec<datarig_core::driver::ColumnMeta>, &Vec<Vec<Cell>>, bool) {
    match evs.last() {
        Some(DbEvent::Page { columns: Some(c), rows, more, .. }) => (c, rows, *more),
        other => panic!("not a page: {other:?}"),
    }
}

fn released(evs: &[DbEvent]) -> bool {
    evs.iter().any(|e| matches!(e, DbEvent::Released { .. }))
}

/// The run's `Info`, if any.
fn info(evs: &[DbEvent]) -> Option<StatementInfo> {
    evs.iter().find_map(|e| match e {
        DbEvent::Info { info, .. } => Some(info.clone()),
        _ => None,
    })
}

/// A TIMESTAMP's value with the offset of the zone it was read in, as a filter writes it, finds
/// its row in a session of any zone: a filter written once and run again after the session's
/// zone changed (or from the history) compares the same instant.
#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_timestamp_is_the_same_instant_in_every_session_zone() {
    use datarig_core::query::{CmpOp, ColumnFacts, ColumnKind, Cond, Target, Value, render};
    let test = "a_filtered_timestamp_is_the_same_instant_in_every_session_zone";
    let Some(url) = my_url(test) else { return };
    let t = Table::make(
        &url,
        "tzfilter",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, at TIMESTAMP(3) NULL)",
            "INSERT INTO {t} VALUES (1, '2024-10-27 00:30:00.250'), (2, '2024-10-27 01:30:00'), (3, NULL)",
        ],
    )
    .await;
    let target = Target {
        utf8mb4: true,
        ..Target::new(
            Dialect::MySql(MySqlMode::default()),
            vec![ColumnFacts { zoned: true, ..ColumnFacts::new("at", ColumnKind::Other) }],
        )
    };
    let text = |s: &str| Value::Text(s.into());
    // Read in +00:00 (row 1) and in -08:00 (row 2, 2024-10-26 17:30 there).
    let filters = [
        (Cond::Cmp { col: "at".into(), op: CmpOp::Eq, value: text("2024-10-27 00:30:00.250+00:00") }, vec!["1"]),
        (
            Cond::In {
                col: "at".into(),
                values: vec![text("2024-10-27 00:30:00.250+00:00"), text("2024-10-26 17:30:00-08:00")],
                negated: false,
            },
            vec!["1", "2"],
        ),
    ];
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut n = 0;
    for zone in ["+00:00", "+05:30", "-08:00", "SYSTEM"] {
        n += 1;
        q.ok(n, &format!("SET time_zone = '{zone}'")).await;
        for (cond, want) in &filters {
            let filter = render(cond, &target).unwrap();
            n += 1;
            let evs = q.run(n, &[&format!("SELECT id FROM {} WHERE {filter} ORDER BY id", t.q())]).await;
            let found: Vec<String> = page_of(&evs).1.iter().map(|r| r[0].clone().unwrap()).collect();
            assert_eq!(found, *want, "{zone}: {filter}");
        }
    }
}

/// A TIMESTAMP's value read in a session at either end of the offsets a session may have
/// (`+14:00`, `-13:59`; MariaDB's `+13:00`, `-12:59`) is written as its instant from UTC, so that it finds its row (and a
/// NULL-safe exclusion leaves out only that row) in a session of any zone: run again from the
/// history after a reconnect, the statement holds no offset another server version would not
/// read.
#[tokio::test(flavor = "multi_thread")]
async fn a_timestamp_picked_at_the_ends_of_the_offsets_is_its_instant_in_every_zone() {
    use datarig_core::query::{CmpOp, ColumnFacts, ColumnKind, Cond, Target, Value, render};
    let test = "a_timestamp_picked_at_the_ends_of_the_offsets_is_its_instant_in_every_zone";
    let Some(url) = my_url(test) else { return };
    let t = Table::make(
        &url,
        "tzends",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, at TIMESTAMP(3) NULL)",
            "INSERT INTO {t} VALUES (1, '2024-10-27 00:30:00.250'), (2, '2024-10-27 01:30:00'), (3, NULL)",
        ],
    )
    .await;
    let target = Target {
        utf8mb4: true,
        ..Target::new(
            Dialect::MySql(MySqlMode::default()),
            vec![ColumnFacts { zoned: true, ..ColumnFacts::new("at", ColumnKind::Other) }],
        )
    };
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut n = 0;
    // MariaDB's offsets end at `+13:00` and `-12:59`.
    let (east, west, picked) = if mariadb(&url).await {
        ("+13:00", "-12:59", ["2024-10-27 13:30:00.250+13:00", "2024-10-26 12:31:00.000-12:59"])
    } else {
        ("+14:00", "-13:59", ["2024-10-27 14:30:00.250+14:00", "2024-10-26 11:31:00.000-13:59"])
    };
    // The values as the sessions at the ends read them.
    let mut picks = Vec::new();
    for (zone, id) in [(east, 1), (west, 2)] {
        n += 1;
        q.ok(n, &format!("SET time_zone = '{zone}'")).await;
        n += 1;
        let evs = q.run(n, &[&format!("SELECT at FROM {} WHERE id = {id}", t.q())]).await;
        picks.push(format!("{}{zone}", page_of(&evs).1[0][0].clone().unwrap()));
    }
    assert_eq!(picks, picked);
    let text = |s: &str| Value::Text(s.into());
    let filters = [
        (Cond::Cmp { col: "at".into(), op: CmpOp::Eq, value: text(&picks[0]) }, vec!["1"]),
        (Cond::Cmp { col: "at".into(), op: CmpOp::Eq, value: text(&picks[1]) }, vec!["2"]),
        (Cond::In { col: "at".into(), values: vec![text(&picks[0]), text(&picks[1])], negated: false }, vec!["1", "2"]),
        (Cond::NotDistinct { col: "at".into(), value: text(&picks[0]), negated: true }, vec!["2", "3"]),
        (Cond::NotDistinct { col: "at".into(), value: text(&picks[1]), negated: true }, vec!["1", "3"]),
    ];
    for (cond, _) in &filters {
        let filter = render(cond, &target).unwrap();
        assert!(!filter.contains(east) && !filter.contains(west), "{filter}");
    }
    for zone in ["+00:00", east, west, "+05:30", "SYSTEM"] {
        n += 1;
        q.ok(n, &format!("SET time_zone = '{zone}'")).await;
        for (cond, want) in &filters {
            let filter = render(cond, &target).unwrap();
            n += 1;
            let evs = q.run(n, &[&format!("SELECT id FROM {} WHERE {filter} ORDER BY id", t.q())]).await;
            let found: Vec<String> = page_of(&evs).1.iter().map(|r| r[0].clone().unwrap()).collect();
            assert_eq!(found, *want, "{zone}: {filter}");
        }
    }
}

/// Numbers of a generated filter, typed as numbers or as text, compare exactly with a wide
/// `DECIMAL`: a string would be compared as a double, which takes 9007199254740993 for
/// 9007199254740992 (in a list, out of one, and between bounds).
#[tokio::test(flavor = "multi_thread")]
async fn generated_numbers_compare_exactly_with_a_wide_decimal() {
    use datarig_core::query::{ColumnFacts, ColumnKind, Cond, Target, Value, render};
    let test = "generated_numbers_compare_exactly_with_a_wide_decimal";
    let Some(url) = my_url(test) else { return };
    let t = Table::make(
        &url,
        "widedec",
        &[
            "CREATE TABLE {t} (n DECIMAL(30,0) NOT NULL)",
            "INSERT INTO {t} VALUES (9007199254740992), (9007199254740993), (9007199254740994)",
        ],
    )
    .await;
    let target = Target {
        utf8mb4: true,
        ..Target::new(Dialect::MySql(MySqlMode::default()), vec![ColumnFacts::new("n", ColumnKind::Number)])
    };
    let text = |s: &str| Value::Text(s.into());
    let num = |s: &str| Value::Number(s.into());
    let (lo, mid, hi) = ("9007199254740992", "9007199254740993", "9007199254740994");
    let r#in = |values, negated| Cond::In { col: "n".into(), values, negated };
    let cases = [
        (r#in(vec![text(lo), text(hi)], false), vec![lo, hi]),
        (r#in(vec![text(lo), num(hi)], false), vec![lo, hi]),
        (r#in(vec![text(lo), text(hi)], true), vec![mid]),
        (Cond::Between { col: "n".into(), lo: text("9007199254740990"), hi: text(lo), negated: false }, vec![lo]),
        (Cond::Between { col: "n".into(), lo: num("9007199254740990"), hi: text(lo), negated: true }, vec![mid, hi]),
        // An exponent, zero, positive or negative, typed or in quotes: the exact decimal.
        (r#in(vec![text("9007199254740992e0"), num("9007199254740994E0")], false), vec![lo, hi]),
        (r#in(vec![num("900719925474099.2e1"), text("90071992547409940e-1")], true), vec![mid]),
        (
            Cond::Between {
                col: "n".into(),
                lo: text("900719925474099e1"),
                hi: num("90071992547409920e-1"),
                negated: false,
            },
            vec![lo],
        ),
    ];
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    for (n, (cond, want)) in cases.into_iter().enumerate() {
        let filter = render(&cond, &target).unwrap();
        let evs = q.run(n as u64 + 1, &[&format!("SELECT n FROM {} WHERE {filter} ORDER BY n", t.q())]).await;
        let found: Vec<String> = page_of(&evs).1.iter().map(|r| r[0].clone().unwrap()).collect();
        assert_eq!(found, want, "{filter}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_small_result_is_one_page_and_nothing_stays_open() {
    let Some(url) = my_url("a_small_result_is_one_page_and_nothing_stays_open") else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, "small").await;
    let evs = c.run(1, &["SELECT 1 AS a, 'x' AS b, NULL AS c"]).await;
    let (cols, rows, more) = page_of(&evs);
    assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!((cols[0].kind, cols[1].kind), (ValueKind::Integer, ValueKind::Text));
    assert_eq!(rows, &vec![vec![Some("1".to_string()), Some("x".to_string()), None]]);
    assert!(!more && !released(&evs));
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::TxOpen(true))));
}

/// The metadata locks connection `id` holds on table `shop.<name>`.
async fn table_locks(a: &mut mysql_async::Conn, id: u64, name: &str) -> u64 {
    let sql = format!(
        "SELECT COUNT(*) FROM performance_schema.metadata_locks m JOIN performance_schema.threads th \
         ON th.THREAD_ID = m.OWNER_THREAD_ID WHERE th.PROCESSLIST_ID = {id} AND m.OBJECT_TYPE = 'TABLE' \
         AND m.OBJECT_NAME = '{name}'"
    );
    a.query_first::<u64, _>(sql).await.unwrap().unwrap()
}

/// Every metadata lock connection `id` holds or asked for, of any object.
async fn metadata_locks_of(a: &mut mysql_async::Conn, id: u64) -> u64 {
    let sql = format!(
        "SELECT COUNT(*) FROM performance_schema.metadata_locks m JOIN performance_schema.threads th \
         ON th.THREAD_ID = m.OWNER_THREAD_ID WHERE th.PROCESSLIST_ID = {id}"
    );
    a.query_first::<u64, _>(sql).await.unwrap().unwrap()
}

/// The thread state of a session waiting for a metadata lock, as a `LIKE` pattern. The server
/// lists every metadata lock request as `PENDING` for a moment before it grants it, even one
/// nothing stands in the way of; only a request the session waits for shows this state (for as
/// long as it waits), so a `PENDING` row counts as a wait only together with it.
const METADATA_LOCK_WAIT: &str = "Waiting for % metadata lock";

/// What connection `other` waits for that connection `ours` holds: a metadata lock it waits for
/// ([`METADATA_LOCK_WAIT`]) on an object `ours` has a granted lock on, or an InnoDB row lock
/// `ours` blocks it with; each as a line that says what.
async fn waits_on(a: &mut mysql_async::Conn, other: u64, ours: u64) -> Vec<String> {
    let sql = format!(
        "SELECT CONCAT('metadata ', w.OBJECT_TYPE, ' ', IFNULL(w.OBJECT_SCHEMA, ''), '.', IFNULL(w.OBJECT_NAME, ''), \
           ': ours ', m.LOCK_TYPE, ' ', m.LOCK_STATUS) \
         FROM performance_schema.metadata_locks w \
         JOIN performance_schema.threads tw ON tw.THREAD_ID = w.OWNER_THREAD_ID \
         JOIN performance_schema.metadata_locks m ON m.OBJECT_TYPE = w.OBJECT_TYPE \
           AND m.OBJECT_SCHEMA <=> w.OBJECT_SCHEMA AND m.OBJECT_NAME <=> w.OBJECT_NAME \
         JOIN performance_schema.threads tm ON tm.THREAD_ID = m.OWNER_THREAD_ID \
         WHERE tw.PROCESSLIST_ID = {other} AND w.LOCK_STATUS = 'PENDING' \
           AND tw.PROCESSLIST_STATE LIKE '{METADATA_LOCK_WAIT}' AND tm.PROCESSLIST_ID = {ours} \
           AND m.LOCK_STATUS = 'GRANTED' \
         UNION ALL SELECT CONCAT('row lock of ', w.OBJECT_SCHEMA, '.', w.OBJECT_NAME) \
         FROM performance_schema.data_lock_waits l \
         JOIN performance_schema.data_locks w ON w.ENGINE_LOCK_ID = l.REQUESTING_ENGINE_LOCK_ID \
         JOIN performance_schema.threads tw ON tw.THREAD_ID = l.REQUESTING_THREAD_ID \
         JOIN performance_schema.threads tb ON tb.THREAD_ID = l.BLOCKING_THREAD_ID \
         WHERE tw.PROCESSLIST_ID = {other} AND tb.PROCESSLIST_ID = {ours}"
    );
    if is_mariadb(a).await {
        // MariaDB's row locks are InnoDB's own lists: the waits, by transaction.
        let (metadata, _) = sql.split_once(" UNION ALL ").unwrap();
        let rows = format!(
            "{metadata} UNION ALL SELECT CONCAT('row lock of ', \
               REPLACE(SUBSTRING_INDEX(l.lock_table, '.', 1), '`', ''), '.', \
               REPLACE(SUBSTRING_INDEX(l.lock_table, '.', -1), '`', '')) \
             FROM information_schema.INNODB_LOCK_WAITS w \
             JOIN information_schema.INNODB_TRX r ON r.trx_id = w.requesting_trx_id \
             JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id \
             JOIN information_schema.INNODB_LOCKS l ON l.lock_id = w.requested_lock_id \
             WHERE r.trx_mysql_thread_id = {other} AND b.trx_mysql_thread_id = {ours}"
        );
        let _fresh = innodb_lists().await;
        return a.query(rows).await.unwrap();
    }
    a.query(sql).await.unwrap()
}

/// The metadata locks connection `id` waits for ([`METADATA_LOCK_WAIT`]) on table
/// `shop.<table>`, each as a line that says what. Only the test's own table: DDL of other tests
/// (or of anyone on the server) elsewhere, and server-wide locks (the privilege cache), are not
/// the lookup's doing.
async fn queued(a: &mut mysql_async::Conn, id: u64, table: &str) -> Vec<String> {
    let sql = format!(
        "SELECT CONCAT(m.OBJECT_TYPE, ' ', IFNULL(m.OBJECT_SCHEMA, ''), '.', IFNULL(m.OBJECT_NAME, ''), ' ', m.LOCK_TYPE) \
         FROM performance_schema.metadata_locks m JOIN performance_schema.threads th \
         ON th.THREAD_ID = m.OWNER_THREAD_ID WHERE th.PROCESSLIST_ID = {id} AND m.LOCK_STATUS = 'PENDING' \
         AND th.PROCESSLIST_STATE LIKE '{METADATA_LOCK_WAIT}' \
         AND m.OBJECT_TYPE = 'TABLE' AND m.OBJECT_SCHEMA = 'shop' AND m.OBJECT_NAME = '{table}'"
    );
    a.query(sql).await.unwrap()
}

/// What the side saw while lookups of the metadata session ran ([`watched`]).
struct Seen {
    /// Another session waiting for a lock the metadata session holds ([`waits_on`]).
    held_up: Vec<String>,
    /// The metadata session waiting for a table's lock ([`queued`]).
    queued: Vec<String>,
}

/// `run` (lookups of metadata session `ours` in flight, and whatever else it does), watched from
/// the side through `admin` while it runs and once right after: whether any of connections
/// `others` waits for a lock `ours` holds, and whether `ours` waits for a lock of table
/// `shop.<table>`. Returns what `run` gives and what was seen. It is what the server shows, never
/// how long anything took, and it is sampled: a guard (a lock held between two looks would not
/// be seen), with `queued` the stronger fact (a wait lasts the session's lock wait, 2 s).
async fn watched<T>(
    admin: &str,
    ours: u64,
    others: &[u64],
    table: &str,
    run: impl std::future::Future<Output = T>,
) -> (T, Seen) {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (url, others_owned, stop2, table) = (admin.to_string(), others.to_vec(), stop.clone(), table.to_string());
    let watch = tokio::spawn(async move {
        let mut a = side(&url).await;
        let mut seen = Seen { held_up: Vec::new(), queued: Vec::new() };
        loop {
            // One more look after `run` ended.
            let last = stop2.load(std::sync::atomic::Ordering::SeqCst);
            for other in &others_owned {
                for w in waits_on(&mut a, *other, ours).await {
                    let w = format!("{other}: {w}");
                    if !seen.held_up.contains(&w) {
                        seen.held_up.push(w);
                    }
                }
            }
            for q in queued(&mut a, ours, &table).await {
                if !seen.queued.contains(&q) {
                    seen.queued.push(q);
                }
            }
            if last {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        a.disconnect().await.unwrap();
        seen
    });
    let out = run.await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    (out, watch.await.unwrap())
}

/// An `ALTER TABLE` of `table` (adding column `c9`) from a connection of its own, which waits for
/// the metadata lock another session holds: its connection id once the server shows it waiting
/// (`Waiting for table metadata lock`), and the task that ends with its outcome.
async fn waiting_alter(admin: &str, table: &str) -> (u64, tokio::task::JoinHandle<Result<(), String>>) {
    let (url, table) = (admin.to_string(), table.to_string());
    let (id_tx, id_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut a = side(&url).await;
        a.query_drop("SET SESSION lock_wait_timeout = 60").await.unwrap();
        let _ = id_tx.send(u64::from(a.id()));
        let r = a.query_drop(format!("ALTER TABLE {table} ADD COLUMN c9 INT")).await;
        a.disconnect().await.unwrap();
        r.map_err(|e| e.to_string())
    });
    let id = id_rx.await.unwrap();
    let mut a = side(admin).await;
    // A hang guard, not a measure: the ALTER is seen waiting well within it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !alter_waits(&mut a, id).await {
        assert!(Instant::now() < deadline, "the ALTER never waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    a.disconnect().await.unwrap();
    (id, task)
}

/// Whether connection `id` waits for a table's metadata lock, as the server shows it. Its
/// `STATE` is NULL for a moment between two states (and there is no row once it ended).
async fn alter_waits(a: &mut mysql_async::Conn, id: u64) -> bool {
    let state: Option<Option<String>> =
        a.query_first(format!("SELECT STATE FROM information_schema.PROCESSLIST WHERE ID = {id}")).await.unwrap();
    state.flatten().as_deref() == Some("Waiting for table metadata lock")
}

/// A result on screen holds no metadata lock, so an `ALTER TABLE` of another
/// session goes through; a held result does hold one while its statement runs (one larger than
/// what the network buffers take), until it is read to its end or stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_page_holds_no_metadata_lock_and_a_held_result_does_until_read() {
    let Some((url, admin)) = urls("a_first_page_holds_no_metadata_lock") else { return };
    let test = "mdl";
    // About 60 MB of rows: far more than the server's and the client's socket buffers take.
    let t = numbers(&admin, "mdl", 300_000).await;
    let mut wide = side(&admin).await;
    wide.query_drop(format!("ALTER TABLE {} MODIFY v VARCHAR(200)", t.q())).await.unwrap();
    wide.query_drop(format!("UPDATE {} SET v = REPEAT('x', 200)", t.q())).await.unwrap();
    wide.disconnect().await.unwrap();
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let sql = format!("SELECT * FROM {} ORDER BY id", t.q());
    // Not held (the default): the first page, then nothing open on the server.
    let evs = c.run(1, &[&sql]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, true));
    assert_eq!(table_locks(&mut a, id, &t.name).await, 0, "no metadata lock while the page is on screen");
    assert_eq!(open_transactions(&mut a, id, 0).await, 0, "no transaction");
    let mut alter = side(&admin).await;
    alter.query_drop("SET SESSION lock_wait_timeout = 5").await.unwrap();
    let t0 = Instant::now();
    alter.query_drop(format!("ALTER TABLE {} ADD COLUMN c1 INT", t.q())).await.expect("the ALTER goes through");
    assert!(t0.elapsed() < Duration::from_secs(5));
    // Held: the statement runs on (and keeps its lock) while the result is not read to its end.
    let evs = c.run_as(2, &[&sql], PagingMode::Hold).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, false));
    assert!(table_locks(&mut a, id, &t.name).await > 0, "the held statement keeps its metadata lock");
    alter.query_drop("SET SESSION lock_wait_timeout = 1").await.unwrap();
    match alter.query_drop(format!("ALTER TABLE {} ADD COLUMN c2 INT", t.q())).await {
        Err(mysql_async::Error::Server(e)) => assert_eq!(e.code, 1205, "{e}"),
        other => panic!("the ALTER waited for the held statement: {other:?}"),
    }
    // Stopped (the app closes it at its spill limit): stopped on the server, the lock goes.
    c.session.send(DbCommand::ClosePortal { id: 2 });
    c.ok(3, "SELECT 1").await;
    assert_eq!(table_locks(&mut a, id, &t.name).await, 0, "stopped: the lock is gone");
    alter.query_drop(format!("ALTER TABLE {} ADD COLUMN c2 INT", t.q())).await.expect("the ALTER goes through now");
    alter.disconnect().await.unwrap();
    a.disconnect().await.unwrap();
}

/// Rows the server sent for the last statement of connection `id` whose text is `sql`.
async fn rows_sent(admin: &mut mysql_async::Conn, id: u64, sql: &str) -> Option<u64> {
    admin
        .exec_first(
            "SELECT h.ROWS_SENT FROM performance_schema.events_statements_history h \
             JOIN performance_schema.threads t ON t.THREAD_ID = h.THREAD_ID \
             WHERE t.PROCESSLIST_ID = ? AND h.SQL_TEXT = ? ORDER BY h.EVENT_ID DESC LIMIT 1",
            (id, sql),
        )
        .await
        .expect("events_statements_history reads")
}

/// A result with a cap (`max_rows`) reads no row past it from the server, on its first page
/// and its later ones, held or not, and run again past the rows it has: the server sends
/// exactly the capped rows, and the result ends there.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_result_reads_no_row_past_its_cap() {
    let test = "a_capped_result_reads_no_row_past_its_cap";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "fix1cap", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut a = side(&admin).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let execute = |id: u64, sql: &str, paging: PagingMode, max_rows: Option<u64>| DbCommand::Execute {
        id,
        statements: vec![sql.to_string()],
        paging,
        tx: TxRule::Auto,
        max_rows,
    };
    // Within the first page, not held.
    let first = format!("SELECT id FROM {} ORDER BY id", t.q());
    c.session.send(execute(1, &first, PagingMode::NoHold, Some(3)));
    let evs = c.answer(1).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (3, false, false));
    c.ok(2, "SELECT 1").await;
    assert_eq!(rows_sent(&mut a, id, &first).await, Some(3), "no row past the cap, none to look ahead");
    // Past the first page, held: the next page stops at the cap.
    let held = format!("SELECT id AS held FROM {} ORDER BY id", t.q());
    c.session.send(execute(3, &held, PagingMode::Hold, Some(503)));
    let evs = c.answer(3).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more), (PAGE, true));
    c.session.send(DbCommand::FetchMore { id: 3 });
    match c.next(30).await {
        DbEvent::Page { id: 3, columns: None, rows, more, .. } => assert_eq!((rows.len(), more), (3, false)),
        other => panic!("{other:?}"),
    }
    c.ok(4, "SELECT 1").await;
    assert_eq!(rows_sent(&mut a, id, &held).await, Some(503));
    // Run again past the rows it has: the rows skipped, then what the cap leaves.
    let resumed = format!("SELECT id AS resumed FROM {} ORDER BY id", t.q());
    c.session.send(DbCommand::Resume {
        id: 5,
        sql: resumed.clone(),
        skip: 500,
        paging: PagingMode::NoHold,
        max_rows: Some(3),
    });
    let evs = c.answer(5).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.first().cloned(), rows.len(), more), (Some(vec![Some("501".into())]), 3, false));
    c.ok(6, "SELECT 1").await;
    assert_eq!(rows_sent(&mut a, id, &resumed).await, Some(503));
    a.disconnect().await.unwrap();
}

/// The `KILL` statements the server has run so far, all sessions' together: other tests running
/// at the same time move it too.
async fn kills(admin: &mut mysql_async::Conn) -> u64 {
    let row: Option<(String, String)> = admin.query_first("SHOW GLOBAL STATUS LIKE 'Com_kill'").await.unwrap();
    row.expect("Com_kill").1.parse().unwrap()
}

/// How many times a run that must not send a `KILL` is tried. The server counts `KILL`
/// statements only for all sessions together, so one run the count moved across proves
/// nothing; a run it did not move across proves that run sent none.
const KILL_ATTEMPTS: usize = 5;

/// A capped result that ends at its cap, on its first page, a later one, or a later one of
/// only the row carried over, reads the end the server's limit put there: no `KILL QUERY` is
/// sent to stop it. A driver that sent one would send one on every attempt, so no attempt
/// would leave the count where it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_result_that_ends_at_its_cap_is_not_killed() {
    let test = "a_capped_result_that_ends_at_its_cap_is_not_killed";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "fix2kill", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut a = side(&admin).await;
    let phases = [
        ("first page", "id", 3, (3, false), None),
        ("later page", "id AS later", 503, (PAGE, true), Some(3)),
        ("carried row only", "id AS carried", 501, (PAGE, true), Some(1)),
    ];
    let mut id = 0;
    for (phase, column, cap, first, last) in phases {
        let mut quiet = false;
        for _ in 0..KILL_ATTEMPTS {
            let before = kills(&mut a).await;
            id += 2;
            let run = id - 1;
            c.session.send(DbCommand::Execute {
                id: run,
                statements: vec![format!("SELECT {column} FROM {} ORDER BY id", t.q())],
                paging: PagingMode::Hold,
                tx: TxRule::Auto,
                max_rows: Some(cap),
            });
            let evs = c.answer(run).await;
            assert_eq!((page_of(&evs).1.len(), page_of(&evs).2), first, "{phase}");
            if let Some(last) = last {
                c.session.send(DbCommand::FetchMore { id: run });
                match c.next(30).await {
                    DbEvent::Page { id: got, columns: None, rows, more, .. } if got == run => {
                        assert_eq!((rows.len(), more), (last, false), "{phase}");
                    }
                    other => panic!("{phase}: {other:?}"),
                }
            }
            c.ok(id, "SELECT 1").await;
            if kills(&mut a).await == before {
                quiet = true;
                break;
            }
        }
        assert!(quiet, "{phase}: a KILL ran during every one of {KILL_ATTEMPTS} attempts");
    }
    a.disconnect().await.unwrap();
}

/// A capped read that reads the outcome of the statement before it (`FOUND_ROWS()`) keeps the
/// session's row limit, which would let the server read past the cap: it is not sent. A capped
/// result no limit of the server's stops (a procedure's) is stopped at its cap, never read on.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_read_is_never_read_past_its_cap() {
    let test = "a_capped_read_is_never_read_past_its_cap";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "fix2out", 1200).await;
    let p = format!("zz_it_fix2call_{}", std::process::id());
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{p}() SQL SECURITY INVOKER SELECT id, REPEAT('x', 2000) AS v, SLEEP(0.005) AS s FROM {}",
        t.q()
    ))
    .await
    .unwrap();
    let _end = EndSessions { admin: admin.clone(), test };
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let capped = |id: u64, sql: &str| DbCommand::Execute {
        id,
        statements: vec![sql.to_string()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: Some(3),
    };
    let outcome = format!("SELECT id FROM {} WHERE FOUND_ROWS() >= 0 ORDER BY id", t.q());
    c.session.send(capped(1, &outcome));
    let evs = c.answer(1).await;
    assert!(matches!(failures(&evs, 1)[..], [DbEvent::Failed { error: DbError::CappedOutcome, .. }]), "{evs:?}");
    c.ok(2, "SELECT 1").await;
    assert_eq!(rows_sent(&mut a, id, &outcome).await, None, "never sent");
    // Without a cap it runs as before (and the server's history has it).
    c.ok(3, &outcome).await;
    // The server records a statement in its history after it answered it: once the next one
    // answered, it is there.
    c.ok(4, "SELECT 1").await;
    assert!(rows_sent(&mut a, id, &outcome).await.is_some());
    // A procedure's result: the session's limit does not stop it.
    let t0 = Instant::now();
    c.session.send(capped(5, &format!("CALL shop.{p}()")));
    let evs = c.answer(5).await;
    assert_eq!((page_of(&evs).1.len(), page_of(&evs).2), (3, false));
    assert!(t0.elapsed() < Duration::from_secs(4), "not read to its end: {:?}", t0.elapsed());
    c.ok(6, "SELECT 1").await;
    // The rows its statement sent (a procedure's statement, as the server records it).
    let sent: Option<u64> = a
        .exec_first(
            "SELECT MAX(h.ROWS_SENT) FROM performance_schema.events_statements_history h \
             JOIN performance_schema.threads t ON t.THREAD_ID = h.THREAD_ID \
             WHERE t.PROCESSLIST_ID = ? AND h.EVENT_NAME = 'statement/sp/stmt'",
            (id,),
        )
        .await
        .expect("events_statements_history reads")
        .flatten();
    let sent = sent.expect("the procedure's statement ran");
    assert!(sent < 600, "stopped near its cap: {sent}");
    // A cap past the first page: the result is not held, so it is stopped after that page, not
    // read on to its end past the cap.
    let t0 = Instant::now();
    c.session.send(DbCommand::Execute {
        id: 7,
        statements: vec![format!("CALL shop.{p}()")],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: Some(PAGE as u64 + 3),
    });
    let evs = c.answer(7).await;
    assert_eq!((page_of(&evs).1.len(), page_of(&evs).2), (PAGE, true), "the first page, more to come");
    assert!(t0.elapsed() < Duration::from_secs(5), "not read to its end: {:?}", t0.elapsed());
    c.ok(8, "SELECT 1").await;
    let sent: Option<u64> = a
        .exec_first(
            "SELECT h.ROWS_SENT FROM performance_schema.events_statements_history h \
             JOIN performance_schema.threads t ON t.THREAD_ID = h.THREAD_ID \
             WHERE t.PROCESSLIST_ID = ? AND h.EVENT_NAME = 'statement/sp/stmt' \
             ORDER BY h.EVENT_ID DESC LIMIT 1",
            (id,),
        )
        .await
        .expect("events_statements_history reads")
        .flatten();
    let sent = sent.expect("the procedure's statement ran");
    assert!(sent <= PAGE as u64 + 3 + 64, "stopped near its cap: {sent}");
    a.disconnect().await.unwrap();
}

/// A capped statement with a `LIMIT` of its own (which wins over the session's row limit) is not
/// taken for one the server stops at the cap: held or not, it is stopped there, never read on to
/// the end of its own limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_read_with_its_own_limit_is_stopped_at_the_cap() {
    let test = "a_capped_read_with_its_own_limit_is_stopped_at_the_cap";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "ownlimit", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let sql = format!("SELECT id, REPEAT('x', 2000) AS v, SLEEP(0.005) AS s FROM {} LIMIT 1000", t.q());
    for (id, paging) in [(1, PagingMode::NoHold), (3, PagingMode::Hold)] {
        let t0 = Instant::now();
        c.session.send(DbCommand::Execute {
            id,
            statements: vec![sql.clone()],
            paging,
            tx: TxRule::Auto,
            max_rows: Some(3),
        });
        let evs = c.answer(id).await;
        assert_eq!((page_of(&evs).1.len(), page_of(&evs).2), (3, false), "{paging:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "{paging:?}: not read to its own limit: {:?}", t0.elapsed());
        c.ok(id + 1, "SELECT 1").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_page_runs_the_statement_again_past_the_rows_it_has() {
    let Some((url, admin)) = urls("the_next_page_runs_the_statement_again") else { return };
    let t = numbers(&admin, "resume", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "resume").await;
    let sql = format!("SELECT id FROM {} ORDER BY id", t.q());
    let evs = c.run(1, &[&sql]).await;
    assert_eq!(page_of(&evs).1.len(), PAGE);
    c.session.send(DbCommand::Resume {
        max_rows: None,
        id: 2,
        sql: sql.clone(),
        skip: PAGE as u64,
        paging: PagingMode::NoHold,
    });
    let evs = c.answer(2).await;

    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.first().cloned(), rows.len(), more), (Some(vec![Some("501".into())]), PAGE, true));
    assert!(released(&evs));
    c.session.send(DbCommand::Resume {
        max_rows: None,
        id: 3,
        sql: sql.clone(),
        skip: 1000,
        paging: PagingMode::NoHold,
    });
    let evs = c.answer(3).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (200, false, false));
    // Past its end: an empty last page.
    c.session.send(DbCommand::Resume { max_rows: None, id: 4, sql, skip: 5000, paging: PagingMode::NoHold });
    let evs = c.answer(4).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more), (0, false));
    // A view, or a text off the allowlist, is not run again.
    c.session.send(DbCommand::Resume {
        max_rows: None,
        id: 5,
        sql: "SELECT * FROM shop.order_summary".into(),
        skip: 1,
        paging: PagingMode::NoHold,
    });
    match c.answer(5).await.pop() {
        Some(DbEvent::Failed { error: DbError::NotRepeatable(r), .. }) => {
            assert_eq!(r, datarig_core::sql::risk::repeat::NotRepeatable::NotATable("shop.order_summary".into()))
        }
        other => panic!("{other:?}"),
    }
    c.session.send(DbCommand::Resume {
        max_rows: None,
        id: 6,
        sql: "SELECT RAND()".into(),
        skip: 1,
        paging: PagingMode::NoHold,
    });
    assert!(matches!(c.answer(6).await.pop(), Some(DbEvent::Failed { error: DbError::NotRepeatable(_), .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_the_user_sets_is_kept_and_the_session_pages_again_after_it() {
    let Some((url, admin)) = urls("a_limit_the_user_sets_is_kept") else { return };
    let t = numbers(&admin, "limit", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "limit").await;
    let sql = format!("SELECT id FROM {} ORDER BY id", t.q());
    c.ok(1, "SET sql_select_limit = 3").await;
    let evs = c.run(2, &[&sql]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more), (3, false), "the user's limit wins");
    // Its warnings stay readable: no setting of the session's runs before a SHOW.
    let evs = c.run(3, &["SELECT 1 / 0"]).await;
    assert_eq!(info(&evs).map(|i| i.warnings), Some(1));
    let evs = c.run(4, &["SHOW WARNINGS"]).await;
    assert_eq!(page_of(&evs).1.len(), 1, "the division's warning");
    c.ok(5, "SET sql_select_limit = DEFAULT").await;
    let evs = c.run(6, &[&sql]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more), (PAGE, true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_the_limit_does_not_stop_is_read_and_only_its_page_kept() {
    let Some((url, admin)) = urls("a_result_the_limit_does_not_stop") else { return };
    let t = numbers(&admin, "explicit", 1200).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "explicit").await;
    let evs = c.run(1, &[&format!("SELECT id FROM {} ORDER BY id LIMIT 1100", t.q())]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, true));
    // The session is free at once (the rest was read).
    let evs = c.run(2, &["SELECT 2"]).await;
    assert_eq!(page_of(&evs).1, &vec![vec![Some("2".to_string())]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn statements_of_a_run_go_one_by_one_and_say_what_they_did() {
    let Some((url, admin)) = urls("statements_of_a_run_go_one_by_one") else { return };
    let t = Table::make(&admin, "run", &["CREATE TABLE {t} (id INT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(10))"]).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "run").await;
    let ins = format!("INSERT INTO {} (v) VALUES ('a'), ('b')", t.q());
    let upd = format!("UPDATE {} SET v = 'c' WHERE id = 1", t.q());
    let sel = format!("SELECT v FROM {} ORDER BY id", t.q());
    let evs = c.run(1, &[&ins, &upd, &sel]).await;
    let finished: Vec<(usize, String)> = evs
        .iter()
        .filter_map(|e| match e {
            DbEvent::Finished { index, outcome, .. } => Some((*index, format!("{outcome:?}"))),
            _ => None,
        })
        .collect();
    assert_eq!(finished, [(0, "Affected(2)".to_string()), (1, "Affected(1)".to_string())]);
    let infos: Vec<(usize, StatementInfo)> = evs
        .iter()
        .filter_map(|e| match e {
            DbEvent::Info { index, info, .. } => Some((*index, info.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(infos[0].0, 0);
    assert_eq!(infos[0].1.insert_id, Some(1), "the first id an INSERT of several rows generated");
    assert!(infos[0].1.message.as_deref().is_some_and(|m| m.starts_with("Records: 2")), "{infos:?}");
    assert_eq!(infos[1].1.message.as_deref(), Some("Rows matched: 1  Changed: 1  Warnings: 0"));
    assert_eq!(page_of(&evs).1, &vec![vec![Some("c".to_string())], vec![Some("b".to_string())]]);
    // A failure stops the run there.
    let evs = c.run(2, &["SELECT * FROM shop.zz_it_no_such_table", "SELECT 1"]).await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::Server(m), cancelled: false, .. }) => {
            assert!(m.starts_with("ERROR 1146 (42S02): "), "{m}")
        }
        other => panic!("{other:?}"),
    }
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Started { index: 1, .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_users_transaction_follows_the_servers_flags() {
    let Some((url, admin)) = urls("the_users_transaction_follows_the_servers_flags") else { return };
    let t = Table::make(&admin, "tx", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "tx").await;
    let tx_events = |evs: &[DbEvent]| -> Vec<String> {
        evs.iter()
            .filter_map(|e| match e {
                DbEvent::Block(b) => Some(format!("block {b}")),
                DbEvent::TxOpen(b) => Some(format!("tx {b}")),
                _ => None,
            })
            .collect()
    };
    assert_eq!(tx_events(&c.run(1, &["BEGIN"]).await), ["block true", "tx true"]);
    c.ok(2, &format!("INSERT INTO {} VALUES (1)", t.q())).await;
    // A failure does not end it (MySQL keeps the transaction).
    let evs = c.run(3, &[&format!("INSERT INTO {} VALUES (1)", t.q())]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { .. })));
    assert!(tx_events(&evs).is_empty(), "still open: {evs:?}");
    // Another BEGIN commits it and opens a new one: both said.
    assert_eq!(
        tx_events(&c.run(4, &["START TRANSACTION"]).await),
        ["block false", "tx false", "block true", "tx true"]
    );
    // DDL commits it implicitly.
    side(&admin).await.query_drop(format!("DROP TABLE IF EXISTS {}_x", t.q())).await.unwrap();
    let evs = c.run(5, &[&format!("CREATE TABLE {}_x (a INT)", t.q())]).await;
    let _x = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {}_x", t.q()) };
    assert_eq!(tx_events(&evs), ["block false", "tx false"]);
    c.ok(6, &format!("DROP TABLE {}_x", t.q())).await;
    // The row of the first transaction was committed by the second BEGIN.
    let evs = c.run(7, &[&format!("SELECT id FROM {}", t.q())]).await;
    assert_eq!(page_of(&evs).1.len(), 1);
    assert_eq!(tx_events(&c.run(8, &["BEGIN"]).await), ["block true", "tx true"]);
    assert_eq!(tx_events(&c.run(9, &["COMMIT AND CHAIN"]).await), ["block false", "tx false", "block true", "tx true"]);
    assert_eq!(tx_events(&c.run(10, &["ROLLBACK"]).await), ["block false", "tx false"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn results_inside_the_users_transaction_are_held_and_read_on() {
    let Some((url, admin)) = urls("results_inside_the_users_transaction_are_held") else { return };
    let t = numbers(&admin, "inblock", 700).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "inblock").await;
    c.ok(1, "BEGIN").await;
    let evs = c.run(2, &[&format!("SELECT id FROM {} ORDER BY id", t.q())]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, false));
    c.session.send(DbCommand::FetchMore { id: 2 });
    match c.next(30).await {
        DbEvent::Page { id: 2, columns: None, rows, more: false, .. } => assert_eq!(rows.len(), 200),
        other => panic!("{other:?}"),
    }
    c.ok(3, "ROLLBACK").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_result_another_statement_ends_is_stopped_on_the_server() {
    let Some((url, admin)) = urls("a_held_result_another_statement_ends") else { return };
    let test = "heldstop";
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    // A result far longer than a page, held, then another statement: the first one stops.
    let evs = c.run_as(1, &["SELECT * FROM shop.events"], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let t0 = Instant::now();
    let evs = c.run(2, &["SELECT 7"]).await;
    assert_eq!(page_of(&evs).1, &vec![vec![Some("7".to_string())]]);
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    // Nothing runs on the connection once it is done with the answer (the server may show the
    // `SELECT 7` it just answered for a moment), and the held statement never again.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let running: Vec<Option<String>> = a
            .query(format!("SELECT INFO FROM information_schema.PROCESSLIST WHERE ID = {id} AND COMMAND = 'Query'"))
            .await
            .unwrap();
        assert!(!running.iter().flatten().any(|q| q.contains("shop.events")), "the held statement runs: {running:?}");
        if running.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "still running after 5 s: {running:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Closed by the app (its spill limit): the same.
    let evs = c.run_as(3, &["SELECT * FROM shop.events"], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    c.session.send(DbCommand::ClosePortal { id: 3 });
    let evs = c.run(4, &["SELECT 8"]).await;
    assert_eq!(page_of(&evs).1, &vec![vec![Some("8".to_string())]]);
    a.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_stops_the_statement_on_the_server() {
    let Some(url) = my_url("a_cancel_stops_the_statement_on_the_server") else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, "cancel").await;
    let t0 = Instant::now();
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec!["SELECT SLEEP(30)".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    c.session.cancel();
    match c.answer(1).await.pop() {
        Some(DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. }) => {}
        // `SLEEP` interrupted answers its row (1) instead of an error on some servers.
        Some(DbEvent::Page { rows, .. }) => assert_eq!(rows, vec![vec![Some("1".to_string())]]),
        other => panic!("{other:?}"),
    }
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    // The session goes on.
    c.ok(2, "SELECT 1").await;
    // Between two statements of a run: the rest does not run.
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 3,
        statements: vec!["SELECT SLEEP(30)".into(), "SELECT 2".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    c.session.cancel();
    let evs = c.answer(3).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { cancelled: true, .. })), "{evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Started { index: 1, .. })));
    c.ok(4, "SELECT 1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_session_stops_what_it_runs() {
    let Some((url, admin)) = urls("closing_a_session_stops_what_it_runs") else { return };
    let test = "closing";
    let mut a = side(&admin).await;
    let c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec!["SELECT SLEEP(30)".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(c);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let n: u64 = a
            .query_first(format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = {id}"))
            .await
            .unwrap()
            .unwrap();
        if n == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the connection stays");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    a.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_lost_while_a_statement_runs_fails_it_then_is_lost() {
    let Some((url, admin)) = urls("a_connection_lost_while_a_statement_runs") else { return };
    let test = "lostrun";
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec!["SELECT SLEEP(30)".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.query_drop(format!("KILL {id}")).await.unwrap();
    let evs = c.answer(1).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { cancelled: false, .. })), "{evs:?}");
    assert!(matches!(c.next(10).await, DbEvent::Lost { .. }));
    a.disconnect().await.unwrap();
}

/// A procedure of the administrator's that runs as its definer (`SQL SECURITY DEFINER`) and
/// whose result has no end in practice (a table of a million rows joined with itself): the
/// session's user may run it, and may not `KILL QUERY` it (while it runs, the statement is the
/// definer's). Joined by a range on the key, so the server streams rows from the first one on
/// (a cross join builds a hash table first, saying nothing for as long as 25 s on a loaded
/// server). Dropped again at the end.
async fn endless_definer_procedure(admin: &str, name: &str) -> (String, Cleanup) {
    let p = format!("zz_it_{name}_{}", std::process::id());
    let cleanup = Cleanup { url: admin.to_string(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    let mut a = side(admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{p}() SQL SECURITY DEFINER SELECT a.id FROM shop.events a JOIN shop.events b ON b.id >= a.id"
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    (p, cleanup)
}

/// Every event of `c` until its session is lost (at most `secs`); each page of a held result
/// asks for the next one, as the app reads a held result to its end.
async fn until_lost(c: &mut Conn, secs: u64) -> Vec<DbEvent> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut evs = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(ev)) => ev,
            Ok(None) => panic!("event channel closed: {evs:?}"),
            Err(_) => panic!("the session is not lost within {secs}s: {} events, last {:?}", evs.len(), evs.last()),
        };
        if let DbEvent::Page { id, more: true, .. } = ev {
            c.session.send(DbCommand::FetchMore { id });
        }
        let lost = matches!(ev, DbEvent::Lost { .. });
        evs.push(ev);
        if lost {
            return evs;
        }
    }
}

/// Wait (at most `secs`) for the server to end connection `id`. A connection the client closed
/// ends when its statement next sends or checks: within a second mostly, some seconds while a
/// join builds its hash table on a loaded server.
async fn thread_ends(a: &mut mysql_async::Conn, id: u64, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let n: u64 = a
            .query_first(format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = {id}"))
            .await
            .unwrap()
            .unwrap();
        if n == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "connection {id} is still on the server after {secs}s");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The failures of run `id` among `evs`.
fn failures(evs: &[DbEvent], id: u64) -> Vec<&DbEvent> {
    evs.iter().filter(|e| matches!(e, DbEvent::Failed { id: i, .. } if *i == id)).collect()
}

/// A cancel the server refuses (the statement runs as another account) does not leave the
/// session reading a result without end: it cuts the connection at once, the run ends cancelled
/// (once), the session is lost and says why, the server ends the statement, and a new session
/// works.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_the_server_refuses_ends_the_session_instead_of_reading_on() {
    let test = "a_cancel_the_server_refuses_ends_the_session";
    let Some((url, admin)) = urls(test) else { return };
    let (p, _p) = endless_definer_procedure(&admin, "refused").await;
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec![format!("CALL shop.{p}()")],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let t0 = Instant::now();
    c.session.cancel();
    let evs = until_lost(&mut c, 20).await;
    // Bounded by the kill's own time limit and the ticks rows must keep coming in.
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    let answers: Vec<_> = evs
        .iter()
        .filter(|e| matches!(e, DbEvent::Page { id: 1, columns: Some(_), .. } | DbEvent::Done { id: 1, .. }))
        .collect();
    assert!(answers.is_empty(), "{answers:?}");
    assert!(
        matches!(failures(&evs, 1)[..], [DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. }]),
        "{evs:?}"
    );
    assert!(
        matches!(evs.last(), Some(DbEvent::Lost { error: DbError::CancelNotTaken(CancelFailure::Refused) })),
        "{evs:?}"
    );
    thread_ends(&mut a, id, 30).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(2, "SELECT 1").await;
    a.disconnect().await.unwrap();
}

/// A cancel the server takes whose statement then rolls back for a long time (a large `UPDATE`
/// undone row by row, saying nothing meanwhile) is waited for: the run ends cancelled once, the
/// session stays, and so does the user's transaction with what it did before the statement.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_taken_by_a_long_rollback_keeps_the_session_and_its_transaction() {
    let test = "a_cancel_taken_by_a_long_rollback";
    let Some((url, admin)) = urls(test) else { return };
    let t = format!("shop.zz_it_rollback_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {t}") };
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS {t}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE {t} (id INT PRIMARY KEY AUTO_INCREMENT, v INT, pad CHAR(100), KEY (v))"))
        .await
        .unwrap();
    for _ in 0..3 {
        a.query_drop(format!("INSERT INTO {t} (v, pad) SELECT 0, 'x' FROM shop.events")).await.unwrap();
    }
    a.query_drop(format!("INSERT INTO {t} (v, pad) SELECT v, pad FROM {t}")).await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(1, "BEGIN").await;
    c.ok(2, &format!("INSERT INTO {t} (v, pad) VALUES (-1, 'marker')")).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 3,
        statements: vec![format!("UPDATE {t} SET v = v + 1, pad = 'y'")],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    // Long enough for its rollback to take longer than any bound a cancel could be given.
    tokio::time::sleep(Duration::from_secs(15)).await;
    c.session.cancel();
    let cancelled = Instant::now();
    let mut evs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(ev)) => ev,
            other => panic!("no answer: {other:?} after {evs:?}"),
        };
        let end = matches!(ev, DbEvent::Failed { id: 3, .. } | DbEvent::Done { id: 3, .. } | DbEvent::Lost { .. });
        evs.push(ev);
        if end {
            break;
        }
    }
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Done { id: 3, .. })), "the update ended before the cancel");
    assert!(
        matches!(failures(&evs, 3)[..], [DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. }]),
        "{evs:?}"
    );
    // A long wait says, every few seconds, that the server still stops the statement.
    if cancelled.elapsed() > Duration::from_secs(8) {
        assert!(evs.iter().any(|e| matches!(e, DbEvent::Stopping { id: 3 })), "{evs:?}");
    }
    // The session and its transaction go on: the marker is still there, and nothing is lost.
    let more = c.run(4, &[&format!("SELECT v FROM {t} WHERE pad = 'marker'")]).await;
    assert!(!more.iter().any(|e| matches!(e, DbEvent::Lost { .. })), "{more:?}");
    assert_eq!(page_of(&more).1, &vec![vec![Some("-1".to_string())]], "{more:?}");
    c.ok(5, "ROLLBACK").await;
    a.disconnect().await.unwrap();
}

// The cancel of a statement that runs another account's code for every row is in
// tests/definer_mysql.rs: it runs alone, away from the account changes made here.

/// A count and the server's question run only what can be run again, which is never code of
/// the server's (a function, a view): nothing in them runs as another account, so no kill of
/// theirs is refused. What a definer function in them gets is a refusal before anything runs;
/// a count stopped by a cancel says so, and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn counts_and_questions_never_run_another_accounts_code() {
    let test = "counts_and_questions_never_run";
    let Some((url, admin)) = urls(test) else { return };
    let f = format!("zz_it_cntfn_{}", std::process::id());
    let _f = Cleanup { url: admin.clone(), sql: format!("DROP FUNCTION IF EXISTS shop.{f}") };
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP FUNCTION IF EXISTS shop.{f}")).await.unwrap();
    a.query_drop(format!(
        "CREATE FUNCTION shop.{f}(x INT) RETURNS INT DETERMINISTIC SQL SECURITY DEFINER RETURN SLEEP(1) + x"
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let with_fn = format!("SELECT COUNT(*) FROM (\nSELECT shop.{f}(id) FROM shop.events\n) AS datarig_count");
    let t0 = Instant::now();
    assert!(matches!(count(&mut c, 1, with_fn).await.0, Err(DbError::NotRepeatable(_))));
    assert!(t0.elapsed() < Duration::from_secs(5), "nothing ran: {:?}", t0.elapsed());
    c.session.send(DbCommand::CheckRepeat { id: 2, sql: format!("SELECT shop.{f}(id) FROM shop.events") });
    assert!(matches!(
        c.wait(|e| matches!(e, DbEvent::RepeatChecked { .. }), 30).await,
        DbEvent::RepeatChecked { result: Err(DbError::NotRepeatable(_)), .. }
    ));
    // A long count of tables (every pair is looked at: no shortcut from the tables' sizes),
    // cancelled.
    let long =
        "SELECT COUNT(*) FROM (\nSELECT a.id FROM shop.events a JOIN shop.events b ON a.id < b.id\n) AS datarig_count";
    c.session.send(DbCommand::Count { id: 3, sql: long.to_string(), limit: None });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    c.session.cancel();
    match c.wait(|e| matches!(e, DbEvent::Counted { .. } | DbEvent::Lost { .. }), 30).await {
        DbEvent::Counted { id: 3, result: Err(DbError::Cancelled), .. } => {}
        other => panic!("{other:?}"),
    }
    c.ok(4, "SELECT 1").await;
}

/// A cancel the server refuses of a statement that sends nothing (a `SQL SECURITY DEFINER`
/// procedure that counts): cutting the connection would not stop it (the server does not look
/// at the connection meanwhile), so the session keeps waiting, says why every few seconds, and
/// stays; the statement is still on the server. Once an administrator kills it, the run ends
/// and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_cancel_of_a_silent_statement_keeps_the_session_and_says_why() {
    let test = "a_refused_cancel_of_a_silent_statement";
    let Some((url, admin)) = urls(test) else { return };
    let p = format!("zz_it_silent_{}", std::process::id());
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{p}() SQL SECURITY DEFINER \
         SELECT COUNT(*) FROM shop.events a JOIN shop.events b ON a.id < b.id"
    ))
    .await
    .unwrap();
    // Dropped first: the statement the test leaves running goes, and the drop does not wait
    // behind it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec![format!("CALL shop.{p}()")],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    c.session.cancel();
    // Two of its words, and nothing else: no answer, no loss.
    let mut said = 0;
    let deadline = Instant::now() + Duration::from_secs(20);
    while said < 2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(DbEvent::CancelRefused { id: 1 })) => said += 1,
            Ok(Some(
                ev @ (DbEvent::Failed { .. } | DbEvent::Done { .. } | DbEvent::Page { .. } | DbEvent::Lost { .. }),
            )) => {
                panic!("{ev:?}")
            }
            Ok(Some(_)) => {}
            other => panic!("{other:?} after {said} words"),
        }
    }
    let running: Option<String> =
        a.query_first(format!("SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = {id}")).await.unwrap();
    assert_eq!(running.as_deref(), Some("Query"), "the statement is still on the server");
    // An administrator stops it: the run ends, the session goes on.
    a.query_drop(format!("KILL QUERY {id}")).await.unwrap();
    let evs = c.answer(1).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. })), "{evs:?}");
    c.ok(2, "SELECT 1").await;
    a.disconnect().await.unwrap();
}

/// A held result of a procedure that runs as another account and goes silent after it (its
/// rows all sent, a long count next): a refused cancel while the app has not asked for the next
/// page keeps the session, as for a statement that sends nothing, and says why; once an
/// administrator stops the procedure, the result reads to its end and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_cancel_of_a_held_result_that_went_silent_keeps_the_session() {
    // A tag no other test's begins with (their sessions' guards match by it).
    let test = "held_went_silent_refused";
    let Some((url, admin)) = urls(test) else { return };
    let p = format!("zz_it_heldsilent_{}", std::process::id());
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{p}() SQL SECURITY DEFINER BEGIN \
         SELECT id FROM shop.events ORDER BY id LIMIT 600; \
         SELECT COUNT(*) FROM shop.events a JOIN shop.events b ON a.id < b.id; END"
    ))
    .await
    .unwrap();
    // Dropped first: the statement the test leaves running goes, and the drop does not wait
    // behind it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let first = c.run_as(1, &[&format!("CALL shop.{p}()")], PagingMode::Hold).await;
    assert!(matches!(first.last(), Some(DbEvent::Page { id: 1, columns: Some(_), more: true, .. })), "{first:?}");
    // Its rows are all on their way: the count runs, saying nothing.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    c.session.cancel();
    let mut said = 0;
    let deadline = Instant::now() + Duration::from_secs(20);
    while said < 2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(DbEvent::CancelRefused { id: 1 })) => said += 1,
            Ok(Some(ev @ (DbEvent::Failed { .. } | DbEvent::Lost { .. }))) => panic!("{ev:?}"),
            Ok(Some(_)) => {}
            other => panic!("{other:?} after {said} words"),
        }
    }
    let running: Option<String> =
        a.query_first(format!("SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = {id}")).await.unwrap();
    assert_eq!(running.as_deref(), Some("Query"), "the procedure is still on the server");
    // An administrator stops it: the app reads the result on, and the session goes on.
    a.query_drop(format!("KILL QUERY {id}")).await.unwrap();
    let mut evs = Vec::new();
    loop {
        c.session.send(DbCommand::FetchMore { id: 1 });
        let ev = c
            .wait(
                |e| matches!(e, DbEvent::Page { id: 1, .. } | DbEvent::Failed { id: 1, .. } | DbEvent::Lost { .. }),
                30,
            )
            .await;
        let end = matches!(ev, DbEvent::Page { more: false, .. } | DbEvent::Failed { .. } | DbEvent::Lost { .. });
        evs.push(ev);
        if end {
            break;
        }
    }
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Lost { .. })), "{evs:?}");
    c.ok(2, "SELECT 1").await;
    a.disconnect().await.unwrap();
}

/// The same for a held result the app reads on after the cancel: its first page was the
/// answer, then one cancelled failure, then the session is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_cancel_of_a_held_result_ends_the_session() {
    let test = "a_refused_cancel_of_a_held_result";
    let Some((url, admin)) = urls(test) else { return };
    let (p, _p) = endless_definer_procedure(&admin, "heldrefused").await;
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let first = c.run_as(1, &[&format!("CALL shop.{p}()")], PagingMode::Hold).await;
    assert!(matches!(first.last(), Some(DbEvent::Page { id: 1, columns: Some(_), more: true, .. })), "{first:?}");
    c.session.send(DbCommand::FetchMore { id: 1 });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t0 = Instant::now();
    c.session.cancel();
    let evs = until_lost(&mut c, 20).await;
    // Bounded by the kill's own time limit and the ticks rows must keep coming in.
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    assert!(
        matches!(failures(&evs, 1)[..], [DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. }]),
        "{evs:?}"
    );
    assert!(
        matches!(evs.last(), Some(DbEvent::Lost { error: DbError::CancelNotTaken(CancelFailure::Refused) })),
        "{evs:?}"
    );
    thread_ends(&mut a, id, 30).await;
    a.disconnect().await.unwrap();
}

/// A held result the app stops itself (it closes it, or the user runs another statement) whose
/// statement the server will not stop is not read to its end either: the session is lost at
/// once (the run was answered with its first page: nothing more for it). Closing a session
/// while such a result is held ends its statement on the server too.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_result_the_server_will_not_stop_is_not_read_to_its_end() {
    let test = "a_held_result_the_server_will_not_stop";
    let Some((url, admin)) = urls(test) else { return };
    let (p, _p) = endless_definer_procedure(&admin, "heldstop").await;
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let first = c.run_as(1, &[&format!("CALL shop.{p}()")], PagingMode::Hold).await;
    assert!(matches!(first.last(), Some(DbEvent::Page { id: 1, columns: Some(_), more: true, .. })), "{first:?}");
    let t0 = Instant::now();
    c.session.send(DbCommand::ClosePortal { id: 1 });
    let evs = until_lost(&mut c, 20).await;
    // Bounded by the kill's own time limit and the ticks rows must keep coming in.
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    assert!(failures(&evs, 1).is_empty(), "{evs:?}");
    assert!(
        matches!(evs.last(), Some(DbEvent::Lost { error: DbError::CancelNotTaken(CancelFailure::Refused) })),
        "{evs:?}"
    );
    thread_ends(&mut a, id, 30).await;
    // Another statement stops it: that run, which never got to run, is answered before the
    // session says it is lost.
    let test = "a_held_result_the_server_will_not_stop_next";
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let first = c.run_as(1, &[&format!("CALL shop.{p}()")], PagingMode::Hold).await;
    assert!(matches!(first.last(), Some(DbEvent::Page { id: 1, columns: Some(_), more: true, .. })), "{first:?}");
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 2,
        statements: vec!["SELECT 1".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    let evs = until_lost(&mut c, 20).await;
    assert!(failures(&evs, 1).is_empty(), "{evs:?}");
    let refused = DbError::CancelNotTaken(CancelFailure::Refused);
    assert!(
        matches!(&failures(&evs, 2)[..], [DbEvent::Failed { error, cancelled: false, .. }] if *error == refused),
        "{evs:?}"
    );
    assert!(matches!(evs.last(), Some(DbEvent::Lost { error }) if *error == refused), "{evs:?}");
    thread_ends(&mut a, id, 30).await;
    // Closing the session.
    let test = "a_held_result_the_server_will_not_stop_closing";
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let first = c.run_as(1, &[&format!("CALL shop.{p}()")], PagingMode::Hold).await;
    assert!(matches!(first.last(), Some(DbEvent::Page { id: 1, columns: Some(_), more: true, .. })), "{first:?}");
    drop(c);
    thread_ends(&mut a, id, 30).await;
    // Closing it while the result is read past its first page, not held (the app gives up on
    // a cancel that is not answered by closing the session): never read on in the background.
    let test = "a_held_result_the_server_will_not_stop_closing_not_held";
    let c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec![format!("CALL shop.{p}()")],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    drop(c);
    thread_ends(&mut a, id, 30).await;
    a.disconnect().await.unwrap();
}

/// How many rows table `q` has, counted by session `c` (run `id`).
/// A `TIMESTAMP` value with the offset of the zone it was read in (as a filter by value takes
/// it, through `export::sql_cells`) finds its row in a session of another zone too, as a filter
/// run again from the history does; the value as shown, without it, is another instant there.
#[tokio::test(flavor = "multi_thread")]
async fn a_timestamp_with_its_offset_is_the_same_instant_in_another_zone() {
    use datarig_core::driver::{ReadIn, SessionValues, ValueKind};
    use datarig_core::export::{SqlColumn, sql_cells};
    let test = "a_timestamp_with_its_offset_is_the_same_instant_in_another_zone";
    let Some(url) = my_url(test) else { return };
    let t = Table::make(
        &url,
        "tzlit",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, at TIMESTAMP(3) NULL)",
            "INSERT INTO {t} VALUES (1, '2024-10-27 00:30:00.250'), (2, '2024-10-27 01:30:00'), (3, NULL)",
        ],
    )
    .await;
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    q.ok(1, "SET time_zone = '+00:00'").await;
    let evs = q.run(2, &[&format!("SELECT id, at FROM {} ORDER BY id", t.q())]).await;
    let (cols, rows, _) = page_of(&evs);
    assert_eq!(cols[1].kind, ValueKind::TimestampTz);
    let read_in = ReadIn::Values(SessionValues { time_zone: "+00:00".into(), charset: "utf8mb4".into() });
    let sql = [SqlColumn {
        name: &cols[1].name,
        type_name: &cols[1].type_name,
        kind: cols[1].kind,
        auto_increment: false,
        ascii_whole_only: false,
        undecodable: false,
        may_be_cut: false,
    }];
    let cells = sql_cells(Dialect::MySql(MySqlMode::default()), &sql, &read_in, None).unwrap();
    let shown: Vec<(String, String)> = rows.iter().filter_map(|r| Some((r[0].clone()?, r[1].clone()?))).collect();
    assert_eq!(shown.len(), 2);
    let offsets_read = !mariadb(&url).await;
    if !offsets_read {
        not_on_mariadb(test, TIMESTAMP_OFFSET);
    }
    let mut n = 10;
    for zone in ["+00:00", "+05:30", "-08:00"] {
        n += 1;
        q.ok(n, &format!("SET time_zone = '{zone}'")).await;
        for (id, v) in &shown {
            if offsets_read {
                let literal = cells.cell(0, v).unwrap();
                n += 1;
                let evs = q.run(n, &[&format!("SELECT id FROM {} WHERE at = '{literal}'", t.q())]).await;
                let found: Vec<_> = page_of(&evs).1.iter().map(|r| r[0].clone().unwrap()).collect();
                assert_eq!(found, vec![id.clone()], "{zone}: at = '{literal}'");
            }
            n += 1;
            let evs = q.run(n, &[&format!("SELECT id FROM {} WHERE at = '{v}'", t.q())]).await;
            let bare = page_of(&evs).1.len();
            assert_eq!(bare, usize::from(zone == "+00:00"), "{zone}: at = '{v}' (no offset)");
        }
    }
}

/// The rows `rows` (of `cols`, read in the session's values `values`) as a copy as SQL writes them
/// into `shop.<table>` in dialect `d` (the app's own path: `sql_cells`, `SqlCells::literal`, the
/// writer): one `INSERT` a row, or the first value it refuses (its column and why).
fn copied_rows(
    d: Dialect,
    cols: &[datarig_core::driver::ColumnMeta],
    rows: &[Vec<Cell>],
    values: &datarig_core::driver::SessionValues,
    table: &str,
) -> Vec<Result<String, String>> {
    use datarig_core::driver::ReadIn;
    use datarig_core::engine::Fact;
    use datarig_core::export::{Column, Format, Kind, SqlColumn, Target, Writer, sql_cells};
    let sql: Vec<SqlColumn> = cols
        .iter()
        .map(|m| SqlColumn {
            name: &m.name,
            type_name: &m.type_name,
            kind: m.kind,
            auto_increment: false,
            ascii_whole_only: m.ascii_whole_only,
            undecodable: m.undecodable,
            may_be_cut: m.may_be_cut,
        })
        .collect();
    let cells = sql_cells(d, &sql, &ReadIn::Values(values.clone()), None).expect("judged per value");
    let kinds: Vec<Column> = cols.iter().map(|m| Column { name: &m.name, kind: Kind::of_column(m) }).collect();
    rows.iter()
        .map(|r| {
            let taken: Result<Vec<_>, _> = r
                .iter()
                .enumerate()
                .map(|(i, v)| v.as_deref().map(|v| cells.literal(i, v, &Fact::Known(()))).transpose())
                .collect();
            let taken = taken.map_err(|r| format!("refused {} {:?}", r.column, r.why))?;
            let names = cols.iter().map(|m| m.name.as_str()).collect();
            let target = Target::Table { schema: "shop", name: table, columns: names, overriding: false };
            let mut w = Writer::new(Format::Sql(d, target), &kinds);
            w.rows(&[taken.iter().map(|v| v.as_deref()).collect()]);
            Ok(w.finish())
        })
        .collect()
}

/// Runs `sql` on `q` as the next run (`n` counted up), keeping in `last` the session values it
/// reports.
async fn run_noting(
    q: &mut Conn,
    n: &mut u64,
    last: &mut Option<datarig_core::driver::SessionValues>,
    sql: &str,
) -> Vec<DbEvent> {
    *n += 1;
    let evs = q.run(*n, &[sql]).await;
    if let Some(v) = reported(&evs).0 {
        *last = Some(v);
    }
    evs
}

/// Each of `columns` of `shop.zz_bin780` alone, copied as SQL (dialect `d`) in a session whose
/// results are in `charset`, then run back into `shop.zz_bin780_back` with the results in
/// `utf8mb4`: what each row's copy was, and what the first row restored as.
async fn copied_back(
    q: &mut Conn,
    n: &mut u64,
    last: &mut Option<datarig_core::driver::SessionValues>,
    d: Dialect,
    columns: &[(&str, &str, &str)],
    charset: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for (c, _, _) in columns {
        run_noting(q, n, last, &format!("SET NAMES {charset}")).await;
        let values = last.clone().expect("the session says its character set");
        assert_eq!(values.charset, charset);
        let evs = run_noting(q, n, last, &format!("SELECT id, {c} FROM shop.zz_bin780 ORDER BY id")).await;
        let (cols, rows, _) = page_of(&evs);
        let written = copied_rows(d, cols, rows, &values, "zz_bin780_back");
        run_noting(q, n, last, "SET NAMES utf8mb4").await;
        run_noting(q, n, last, "DELETE FROM shop.zz_bin780_back").await;
        let mut said = Vec::new();
        for w in &written {
            match w {
                Err(why) => said.push(why.clone()),
                Ok(sql) => match run_noting(q, n, last, sql).await.last() {
                    Some(DbEvent::Failed { error: DbError::Server(m), .. }) => {
                        said.push(format!("written {sql} failed: {}", m.text))
                    }
                    Some(DbEvent::Failed { error, .. }) => said.push(format!("written {sql} failed: {error:?}")),
                    _ => said.push(format!("written {sql}")),
                },
            }
        }
        let same = format!(
            "SELECT IF(b.id IS NULL, 'not restored', IF(a.{c} <=> b.{c}, 'the same', \
             CONCAT('another value: ', IFNULL(CAST(b.{c} AS CHAR), 'NULL'), ' (', HEX(b.{c}), ')'))) \
             FROM shop.zz_bin780 a LEFT JOIN shop.zz_bin780_back b ON b.id = a.id WHERE a.id = 1"
        );
        let evs = run_noting(q, n, last, &same).await;
        let restored = page_of(&evs).1[0][0].clone().unwrap_or_default();
        out.push(format!("{c}: {} -> {restored}", said.join(" / ")));
    }
    out
}

/// A session whose results are binary (`SET NAMES binary`) gets every text in the binary
/// character set: MariaDB's `INET6`, `UUID` and `INET4`, and text, arrive as the bytes of their
/// text, which the driver takes for bytes, and which a copy as SQL wrote as `X'…'`: restored, a
/// 16-character `INET6` text became another address, and a `UUID` or `INET4` failed. Each such
/// value is refused now, naming its column; NULL is written. With the session's results in
/// `utf8mb4` the same values are text and bytes, copied and restored unchanged, as before. Only
/// temporary tables are made.
#[tokio::test(flavor = "multi_thread")]
async fn values_read_with_binary_results_are_not_copied_as_bytes_of_their_text() {
    let test = "values_read_with_binary_results_are_not_copied_as_bytes_of_their_text";
    let Some(url) = my_url(test) else { return };
    let maria = mariadb(&url).await;
    // MariaDB's types of their own beside text and bytes, as far as its version has them
    // (`INET6` from 10.5, `UUID` from 10.7, `INET4` from 10.10); MySQL has text and bytes alone.
    let mut columns: Vec<(&str, &str, &str)> = Vec::new();
    if maria {
        columns.push(("i", "INET6", "'2001:db8::1:2:34'"));
    }
    if maria && !mariadb_older_than(&url, 10, 7).await {
        columns.push(("u", "UUID", "'123e4567-e89b-12d3-a456-426614174000'"));
    }
    if maria && !mariadb_older_than(&url, 10, 10).await {
        columns.push(("i4", "INET4", "'1.2.3.4'"));
    }
    columns.push(("t", "VARCHAR(20)", "'\u{e9}t\u{e9}'"));
    columns.push(("b", "VARBINARY(4)", "0x00FF"));
    let d = if maria { Dialect::MariaDb(MySqlMode::default()) } else { Dialect::MySql(MySqlMode::default()) };
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let defs: Vec<String> = columns.iter().map(|(c, ty, _)| format!("{c} {ty} NULL")).collect();
    let values: Vec<&str> = columns.iter().map(|(_, _, v)| *v).collect();
    q.ok(1, &format!("CREATE TEMPORARY TABLE shop.zz_bin780 (id INT PRIMARY KEY, {})", defs.join(", "))).await;
    let nulls = ", NULL".repeat(columns.len());
    q.ok(2, &format!("INSERT INTO shop.zz_bin780 VALUES (1, {}), (2{nulls})", values.join(", "))).await;
    q.ok(3, "CREATE TEMPORARY TABLE shop.zz_bin780_back LIKE shop.zz_bin780").await;
    let (mut n, mut last) = (10, None);
    // The session says its values when they change: from latin1, it says utf8mb4 next.
    run_noting(&mut q, &mut n, &mut last, "SET NAMES latin1").await;
    // utf8mb4: text as text, bytes as bytes, every value restored the same.
    let got = copied_back(&mut q, &mut n, &mut last, d, &columns, "utf8mb4").await;
    assert!(got.iter().all(|line| line.ends_with("-> the same")), "{got:#?}");
    // binary: no value of a string type is written; NULL is.
    let got = copied_back(&mut q, &mut n, &mut last, d, &columns, "binary").await;
    let refused: Vec<String> = columns
        .iter()
        .map(|(c, _, _)| {
            format!(
                "{c}: refused {c} BinaryResults / written INSERT INTO `shop`.`zz_bin780_back` (`id`, `{c}`) \
                 VALUES (2, NULL); -> not restored"
            )
        })
        .collect();
    assert_eq!(got, refused);
}

async fn rows_in(c: &mut Conn, id: u64, q: &str) -> String {
    let evs = c.run(id, &[&format!("SELECT COUNT(*) FROM {q}")]).await;
    page_of(&evs).1[0][0].clone().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_keeps_nothing_it_ran() {
    let Some((url, admin)) = urls("explain_analyze_keeps_nothing_it_ran") else { return };
    let t = numbers(&admin, "explain", 10).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "explain").await;
    // The multi-table form: MySQL measures it (a single-table one it does not run at all).
    let delete = format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN {q} y ON y.id = x.id WHERE x.id > 5", q = t.q());
    if mariadb(&url).await {
        let evs = c.run(1, &[&delete]).await;
        assert!(no_plan(evs.last()), "{evs:?}");
        assert_eq!(rows_in(&mut c, 2, &t.q()).await, "10");
        assert!(!evs.iter().any(|e| matches!(e, DbEvent::TxOpen(true))), "no transaction is left open");
        not_on_mariadb("explain_analyze_keeps_nothing_it_ran", NO_PLANS);
        return;
    }
    let evs = c.run(1, &[&delete]).await;
    assert!(page_of(&evs).1[0][0].as_deref().is_some_and(|p| p.contains("Delete")), "{evs:?}");
    assert_eq!(rows_in(&mut c, 2, &t.q()).await, "10");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::TxOpen(true))), "its transaction is not the user's");
    // Inside the user's transaction: what the user did stays, the statement's changes go.
    c.ok(3, "BEGIN").await;
    c.ok(4, &format!("DELETE FROM {} WHERE id = 1", t.q())).await;
    c.ok(5, &delete).await;
    assert_eq!(rows_in(&mut c, 6, &t.q()).await, "9");
    let evs = c.run(7, &["RELEASE SAVEPOINT datarig_explain"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { .. })), "the savepoint is gone");
    c.ok(8, "ROLLBACK").await;
    assert_eq!(rows_in(&mut c, 9, &t.q()).await, "10");
}

/// A write measured by `EXPLAIN ANALYZE` on a table a rollback does not undo (MyISAM) or
/// through a view is not sent: the run says which, and the table keeps its rows (on InnoDB it
/// runs: `explain_analyze_keeps_nothing_it_ran`).
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_of_a_write_a_rollback_cannot_undo_is_refused() {
    let Some((url, admin)) = urls("explain_analyze_not_undone") else { return };
    let fill = "INSERT INTO {t} VALUES (1, 'a'), (2, 'b'), (3, 'c')";
    let t = Table::make(&admin, "myisam", &["CREATE TABLE {t} (id INT PRIMARY KEY, v VARCHAR(9)) ENGINE=MyISAM", fill])
        .await;
    let v = format!("zz_it_undo_v_{}", std::process::id());
    let _v = Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS shop.{v}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("CREATE VIEW shop.{v} AS SELECT id, v FROM {}", t.q())).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, "undo").await;
    let delete = format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN {q} y ON y.id = x.id WHERE x.id > 1", q = t.q());
    let evs = c.run(1, &[&delete]).await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert_eq!(tables, &[format!("shop.{} (MyISAM)", t.name)]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rows_in(&mut c, 2, &t.q()).await, "3");
    // Unqualified, in the current database: the same.
    c.ok(3, "USE shop").await;
    let evs =
        c.run(4, &[&format!("EXPLAIN ANALYZE UPDATE {n} a JOIN {n} b ON b.id = a.id SET a.v = 'z'", n = t.name)]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::NotUndoable(_), .. })), "{evs:?}");
    // Through a view: its tables are not known.
    let evs = c
        .run(5, &[&format!("EXPLAIN ANALYZE UPDATE shop.{v} a JOIN {q} b ON b.id = a.id SET a.v = 'z'", q = t.q())])
        .await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert!(tables.contains(&format!("shop.{v} (VIEW)")), "{tables:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rows_in(&mut c, 6, &format!("{} WHERE v = 'z'", t.q())).await, "0");
    // An `ANALYZE` the classifier cannot read (in an executable comment) is not sent: its tables
    // cannot be read either, whatever their engine.
    let hidden =
        format!("EXPLAIN /*!80000 ANALYZE */ DELETE x FROM {q} x JOIN {q} y ON y.id = x.id WHERE x.id > 1", q = t.q());
    let evs = c.run(70, &[&hidden]).await;
    assert!(
        matches!(evs.last(), Some(DbEvent::Failed { error: DbError::NotUndoable(t), .. }) if t.is_empty()),
        "{evs:?}"
    );
    assert_eq!(rows_in(&mut c, 71, &t.q()).await, "3");
    // Its plan without ANALYZE stays available, and a read is measured as it is.
    let tree = c.run(7, &[&format!("EXPLAIN FORMAT=TREE DELETE FROM {} WHERE id > 1", t.q())]).await;
    let measured = c.run(8, &[&format!("EXPLAIN ANALYZE FORMAT=TREE SELECT * FROM {}", t.q())]).await;
    if mariadb(&url).await {
        // The server's own refusals: no tree format, no `ANALYZE`.
        assert!(matches!(tree.last(), Some(DbEvent::Failed { error: DbError::Server(_), .. })), "{tree:?}");
        assert!(no_plan(measured.last()), "{measured:?}");
        not_on_mariadb("explain_analyze_of_a_write_a_rollback_cannot_undo_is_refused", NO_PLANS);
        return;
    }
    assert!(!matches!(tree.last(), Some(DbEvent::Failed { .. })), "{tree:?}");
    assert!(!matches!(measured.last(), Some(DbEvent::Failed { .. })), "{measured:?}");
}

/// A table named by a keyword (`last`) is checked like any other, and a table with a trigger
/// (whose code may write where the rollback does not reach) is refused like a MyISAM one.
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_checks_keyword_names_and_triggers() {
    let Some((_, admin)) = urls("explain_analyze_keyword_trigger") else { return };
    let t = numbers(&admin, "trig", 3).await;
    let trig = format!("zz_it_trig_{}", std::process::id());
    let _trig = Cleanup { url: admin.clone(), sql: format!("DROP TRIGGER IF EXISTS shop.{trig}") };
    // `last` in a database of this run's own, the table going with it.
    let db = run_database("lastdb");
    let mut a = side(&admin).await;
    a.query_drop(format!("CREATE DATABASE {db}")).await.unwrap();
    let _db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    a.query_drop(format!("CREATE TABLE {db}.`last` (id INT PRIMARY KEY) ENGINE=MyISAM")).await.unwrap();
    a.query_drop(format!("INSERT INTO {db}.`last` VALUES (1), (2)")).await.unwrap();
    a.query_drop(format!("CREATE TRIGGER shop.{trig} BEFORE DELETE ON {} FOR EACH ROW SET @zz_it_trig = 1", t.q()))
        .await
        .unwrap();
    a.disconnect().await.unwrap();
    // The administrator reads every database: no grant is needed, none is left behind.
    let mut c = Conn::open(&admin, SessionRole::Query, false, "kwtrig").await;
    c.ok(1, &format!("USE {db}")).await;
    let evs = c.run(2, &["EXPLAIN ANALYZE DELETE x FROM last x JOIN last y ON y.id = x.id WHERE x.id > 1"]).await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert_eq!(tables, &[format!("{db}.last (MyISAM)")])
        }
        other => panic!("{other:?}"),
    }
    let evs = c
        .run(3, &[&format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN {q} y ON y.id = x.id WHERE x.id > 1", q = t.q())])
        .await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert_eq!(tables, &[format!("shop.{} (trigger)", t.name)]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rows_in(&mut c, 4, &t.q()).await, "3");
    // Both in one statement: each said.
    let both = format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN last y ON y.id = x.id", q = t.q());
    match c.run(5, &[&both]).await.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            // In name order.
            assert_eq!(tables, &[format!("shop.{} (trigger)", t.name), format!("{db}.last (MyISAM)")]);
        }
        other => panic!("{other:?}"),
    }
}

/// Without the `TRIGGER` privilege the data dictionary lists no trigger of a table: its triggers
/// are not known, and an `EXPLAIN ANALYZE` that writes it is not sent.
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_without_seeing_triggers_is_refused() {
    let Some((url, admin)) = urls("explain_analyze_no_trigger_privilege") else { return };
    let t = numbers(&admin, "notrig", 3).await;
    // MariaDB has no `caching_sha2_password`: its own plugin there.
    let identified = if mariadb(&admin).await { "BY 'pw'" } else { "WITH caching_sha2_password BY 'pw'" };
    let account = Account::make(&admin, "notrig_explain", identified).await.unwrap();
    let mut a = side(&admin).await;
    a.query_drop(format!("GRANT DELETE ON {} TO '{}'@'%'", t.q(), account.name)).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&as_user(&url, &account.name, "pw"), SessionRole::Query, false, "notrig").await;
    let evs = c.run(1, &[&format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN {q} y ON y.id = x.id", q = t.q())]).await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert_eq!(tables, &[format!("shop.{} (triggers not visible)", t.name)]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rows_in(&mut c, 2, &t.q()).await, "3");
}

/// The tree text the server gives for the plan statements the app sends reads as a plan:
/// estimates for `FORMAT=TREE`, measures for `ANALYZE`.
#[tokio::test(flavor = "multi_thread")]
async fn the_servers_tree_reads_as_a_plan() {
    use datarig_core::driver::ExplainFormat;
    let Some((url, admin)) = urls("the_servers_tree_reads_as_a_plan") else { return };
    let t = numbers(&admin, "tree", 50).await;
    let mut c = Conn::start(&url, SessionRole::Query, false, "tree");
    let DbEvent::Server(facts) = c.wait(|e| matches!(e, DbEvent::Server(_)), 15).await else { unreachable!() };
    c.wait(|e| matches!(e, DbEvent::Connected), 15).await;
    let stmt =
        format!("SELECT a.v, COUNT(*) FROM {q} a JOIN {q} b ON b.id = a.id WHERE a.id > 10 GROUP BY a.v", q = t.q());
    if mariadb(&url).await {
        // MariaDB's JSON, never measured.
        let json = ExplainFormat::MariaDbJson;
        assert_eq!(datarig_core::engine::said_words(&facts), Some((Some(json), Some(EditFormat::MariaDb))));
        let evs = c.run(1, &[&json.explain_sql(&stmt, false)]).await;
        let (cols, rows, _) = page_of(&evs);
        let text = rows[0][0].as_deref().unwrap();
        assert!(json.holds(&cols[0].name, &cols[0].type_name, text), "{cols:?}\n{text}");
        let plan = json.read(text).unwrap();
        assert!(!plan.analyzed && plan.nodes.len() > 2, "{text}");
        assert_eq!(json.estimated_rows(text), None, "a join has no estimate");
        not_on_mariadb("the_servers_tree_reads_as_a_plan", "its JSON plan is read; no ANALYZE is asked");
        return;
    }
    for (id, analyze) in [(1, false), (2, true)] {
        let sql = ExplainFormat::MySqlTree.explain_sql(&stmt, analyze);
        let evs = c.run(id, &[&sql]).await;
        let (cols, rows, _) = page_of(&evs);
        let text = rows[0][0].as_deref().unwrap();
        assert!(ExplainFormat::MySqlTree.holds(&cols[0].name, &cols[0].type_name, text), "{cols:?}\n{text}");
        let plan = ExplainFormat::MySqlTree.read(text).unwrap();
        assert_eq!(plan.analyzed, analyze, "{text}");
        assert!(plan.nodes.len() > 2, "{text}");
    }
}

/// `EXPLAIN ANALYZE` of a query that calls a function that is not a built-in runs the
/// function, whose writes to a non-transactional table no rollback undoes: a read-only session
/// does not send it.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_does_not_analyze_a_call_of_a_users_function() {
    let Some((url, admin)) = urls("analyze_users_function") else { return };
    let log =
        Table::make(&admin, "fnlog", &["CREATE TABLE {t} (id INT AUTO_INCREMENT PRIMARY KEY) ENGINE=MyISAM"]).await;
    let f = format!("zz_it_fnw_{}", std::process::id());
    let _f = Cleanup { url: admin.clone(), sql: format!("DROP FUNCTION IF EXISTS shop.{f}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP FUNCTION IF EXISTS shop.{f}")).await.unwrap();
    a.query_drop(format!(
        "CREATE FUNCTION shop.{f}(x INT) RETURNS INT DETERMINISTIC MODIFIES SQL DATA \
         BEGIN INSERT INTO {} () VALUES (); RETURN x; END",
        log.q()
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, true, "fnro").await;
    let evs = c.run(1, &[&format!("EXPLAIN ANALYZE FORMAT=TREE SELECT shop.{f}(1)")]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{evs:?}");
    let mut w = Conn::open(&url, SessionRole::Query, false, "fnrw").await;
    assert_eq!(rows_in(&mut w, 1, &log.q()).await, "0", "nothing ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_sql_mode_changes_the_language() {
    let Some(url) = my_url("a_changed_sql_mode_changes_the_language") else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, "mode").await;
    let evs = c.run(1, &["SET SESSION sql_mode = 'ANSI_QUOTES,NO_BACKSLASH_ESCAPES'"]).await;
    let mode = evs.iter().rev().find_map(|e| match e {
        DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => Some(*m),
        _ => None,
    });
    assert!(mode.is_some_and(|m| m.ansi_quotes && m.no_backslash_escapes), "{evs:?}");
    // Said before the run's answer, so the next statement is read in it.
    let at = |pred: fn(&DbEvent) -> bool| evs.iter().rposition(pred).unwrap();
    assert!(at(|e| matches!(e, DbEvent::Language(_))) < at(|e| matches!(e, DbEvent::Done { .. })));
    let evs = c.run(2, &["SET SESSION sql_mode = DEFAULT"]).await;
    assert!(evs.iter().any(
        |e| matches!(e, DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) if !m.ansi_quotes)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn values_of_every_type_read_as_the_server_writes_them() {
    let Some((url, admin)) = urls("values_of_every_type") else { return };
    let t = Table::make(
        &admin,
        "types",
        &[
            "CREATE TABLE {t} (
               i BIGINT UNSIGNED, d DECIMAL(65, 30), f DOUBLE, b BIT(4), t1 TINYINT(1), y YEAR,
               dt DATETIME(6), ts TIMESTAMP(3) NULL, da DATE, tm TIME(2), j JSON, e ENUM('a', 'b'), s SET('x', 'y'),
               bl BLOB, vb VARBINARY(8), g GEOMETRY, c CHAR(3), tx TEXT)",
            "SET SESSION sql_mode = ''",
        ],
    )
    .await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "types").await;
    c.ok(1, "SET SESSION sql_mode = '', time_zone = '+09:00'").await;
    c.ok(
        2,
        &format!(
            "INSERT INTO {} VALUES (18446744073709551615, 12345678901234567890.123456789012345678901234567890, 1.5e300, b'0101', 2, 2024,
             '2024-02-29 23:59:59.123456', '2024-01-01 00:00:00.5', '0000-00-00', '-838:59:59.5', '{{\"a\": [1, 2]}}', 'b', 'x,y',
             X'00FF', X'41', ST_GeomFromText('POINT(1 2)'), 'ab', '\\u{{d55c}}')",
            t.q()
        ),
    )
    .await;
    let evs = c.run(3, &[&format!("SELECT * FROM {}", t.q())]).await;
    let (cols, rows, _) = page_of(&evs);
    // MySQL clamps a TIME to `-838:59:59`; MariaDB's range reaches its fractions.
    // A JSON column is a `LONGTEXT` to MariaDB's clients.
    let my = mariadb(&url).await;
    let tm = if my { "-838:59:59.50" } else { "-838:59:59.00" };
    let json = if my { ("longtext", ValueKind::Text) } else { ("json", ValueKind::Json) };
    let got: Vec<(String, String, ValueKind, Option<String>)> =
        cols.iter().zip(&rows[0]).map(|(c, v)| (c.name.clone(), c.type_name.clone(), c.kind, v.clone())).collect();
    let want = [
        ("i", "bigint unsigned", ValueKind::Integer, "18446744073709551615"),
        ("d", "decimal", ValueKind::Decimal, "12345678901234567890.123456789012345678901234567890"),
        ("f", "double", ValueKind::Float, "1.5e300"),
        ("b", "bit", ValueKind::Bit, "b'0101'"),
        ("t1", "tinyint(1)", ValueKind::Integer, "2"),
        ("y", "year", ValueKind::Integer, "2024"),
        ("dt", "datetime", ValueKind::Timestamp, "2024-02-29 23:59:59.123456"),
        ("ts", "timestamp", ValueKind::TimestampTz, "2024-01-01 00:00:00.500"),
        ("da", "date", ValueKind::Date, "0000-00-00"),
        ("tm", "time", ValueKind::Interval, tm),
        ("j", json.0, json.1, "{\"a\": [1, 2]}"),
        ("e", "enum", ValueKind::Text, "b"),
        ("s", "set", ValueKind::Text, "x,y"),
        ("bl", "blob", ValueKind::Bytes, "0x00FF"),
        ("vb", "varbinary", ValueKind::Bytes, "0x41"),
        ("c", "char", ValueKind::Text, "ab"),
    ];
    for (name, ty, kind, value) in want {
        let g = got.iter().find(|g| g.0 == name).unwrap();
        assert_eq!((g.1.as_str(), g.2, g.3.as_deref()), (ty, kind, Some(value)), "{name}");
    }
    let g = got.iter().find(|g| g.0 == "g").unwrap();
    assert_eq!((g.1.as_str(), g.2), ("geometry", ValueKind::Bytes));
    assert!(g.3.as_deref().is_some_and(|v| v.starts_with("0x00000000")), "SRID 0, then WKB: {:?}", g.3);
    // Every column names the table column it comes from.
    assert!(cols.iter().all(|c| matches!(&c.origin,
        Some(datarig_core::driver::ColumnOrigin::Named { schema, table, column }) if schema == "shop" && *table == t.name && *column == c.name)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_procedures_further_result_sets_are_read_and_said() {
    let Some((url, admin)) = urls("a_procedures_further_result_sets") else { return };
    let name = format!("zz_it_proc_{}", std::process::id());
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{name}")).await.unwrap();
    a.query_drop(format!("CREATE PROCEDURE shop.{name}() BEGIN SELECT 1 AS a; SELECT 2 AS b; END")).await.unwrap();
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{name}") };
    let mut c = Conn::open(&url, SessionRole::Query, false, "proc").await;
    let evs = c.run(1, &[&format!("CALL shop.{name}()")]).await;
    a.query_drop(format!("DROP PROCEDURE shop.{name}")).await.unwrap();
    a.disconnect().await.unwrap();
    assert_eq!(page_of(&evs).1, &vec![vec![Some("1".to_string())]]);
    assert_eq!(info(&evs).map(|i| i.more_results), Some(1));
    c.ok(2, "SELECT 1").await;
}

/// Count with `sql` (run `id`): the count and whether it saw the transaction's snapshot.
async fn count(c: &mut Conn, id: u64, sql: String) -> (Result<u64, DbError>, bool) {
    c.session.send(DbCommand::Count { id, sql, limit: None });
    match c.wait(|e| matches!(e, DbEvent::Counted { .. }), 30).await {
        DbEvent::Counted { result, snapshot, .. } => (result, snapshot),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn counts_and_the_servers_question() {
    let Some((url, admin)) = urls("counts_and_the_servers_question") else { return };
    let t = numbers(&admin, "count", 1234).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "count").await;
    let sql = format!("SELECT COUNT(*) FROM (\nSELECT id FROM {}\n) AS datarig_count", t.q());
    assert_eq!(count(&mut c, 1, sql.clone()).await, (Ok(1234), false));
    c.ok(2, "BEGIN").await;
    assert_eq!(count(&mut c, 3, sql).await, (Ok(1234), true), "REPEATABLE READ: the transaction's snapshot");
    c.ok(4, "ROLLBACK").await;
    let view = "SELECT COUNT(*) FROM (\nSELECT * FROM shop.order_summary\n) AS datarig_count".to_string();
    assert!(matches!(count(&mut c, 5, view).await.0, Err(DbError::NotRepeatable(_))));
    c.session.send(DbCommand::CheckRepeat { id: 6, sql: format!("SELECT id FROM {}", t.q()) });
    assert!(matches!(
        c.wait(|e| matches!(e, DbEvent::RepeatChecked { .. }), 30).await,
        DbEvent::RepeatChecked { result: Ok(()), .. }
    ));
}

/// The InnoDB locks connection `id` holds or waits for on `table` in `shop`.
/// MariaDB lists only the locks of a wait: there, the rows its transaction locks (the tests'
/// sessions touch no other table).
async fn data_locks_of(admin: &mut mysql_async::Conn, id: u64, table: &str) -> u64 {
    if is_mariadb(admin).await {
        let _fresh = innodb_lists().await;
        let n: Option<u64> = admin
            .exec_first(
                "SELECT IFNULL(SUM(trx_rows_locked), 0) FROM information_schema.INNODB_TRX \
                 WHERE trx_mysql_thread_id = ?",
                (id,),
            )
            .await
            .expect("INNODB_TRX reads");
        return n.unwrap_or(0);
    }
    let n: Option<u64> = admin
        .exec_first(
            "SELECT COUNT(*) FROM performance_schema.data_locks l JOIN performance_schema.threads t \
             ON t.THREAD_ID = l.THREAD_ID WHERE t.PROCESSLIST_ID = ? AND l.OBJECT_SCHEMA = 'shop' \
             AND l.OBJECT_NAME = ?",
            (id, table),
        )
        .await
        .expect("data_locks reads");
    n.unwrap_or(0)
}

/// At `SERIALIZABLE` without autocommit InnoDB reads every row of a transaction with a shared
/// lock: outside the user's transaction a count reads in a read-only one of its own at
/// `REPEATABLE READ` and ends it, so it leaves no lock and no transaction behind. The session's
/// own level and autocommit are left as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_locks_no_rows_when_the_session_is_serializable() {
    let test = "a_count_locks_no_rows_when_serializable";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "scount", 100).await;
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.ok(1, "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    let sql = format!("SELECT COUNT(*) FROM (\nSELECT id FROM {}\n) AS datarig_count", t.q());
    let mut run = 1;
    for autocommit in ["1", "0"] {
        run += 1;
        c.ok(run, &format!("SET autocommit = {autocommit}")).await;
        run += 1;
        assert_eq!(count(&mut c, run, sql.clone()).await, (Ok(100), false), "autocommit = {autocommit}");
        assert_eq!(data_locks_of(&mut a, id, &t.name).await, 0, "autocommit = {autocommit}: no lock");
        let on_off = if autocommit == "1" { "ON" } else { "OFF" };
        let my = is_mariadb(&mut a).await;
        if !my {
            assert_eq!(variable_of(&mut a, id, "transaction_isolation").await.as_deref(), Some("SERIALIZABLE"));
            assert_eq!(variable_of(&mut a, id, "autocommit").await.as_deref(), Some(on_off));
        }
        let fresh = innodb_lists().await;
        let open: Option<u64> = a
            .exec_first("SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = ?", (id,))
            .await
            .unwrap();
        drop(fresh);
        assert_eq!(open, Some(0), "autocommit = {autocommit}: no transaction left open");
        if my {
            // MariaDB shows no session's variables to another: asked of the session itself, last.
            run += 1;
            let sql = tx_names(&url, "SELECT @@SESSION.transaction_isolation, CONCAT(@@SESSION.autocommit)").await;
            let evs = c.run(run, &[&sql]).await;
            let want = [Some("SERIALIZABLE".to_string()), Some(on_off.to_string())];
            assert_eq!(page_of(&evs).1[0], want, "autocommit = {autocommit}");
        }
    }
    a.disconnect().await.unwrap();
}

/// A statement refused before it was sent (a `CALL` on a read-only session) sets nothing: after
/// the transaction it was refused in ends, a count runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_refused_unsent_never_marks_the_next_transaction() {
    let test = "a_statement_refused_unsent_never_marks";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "unsent", 5).await;
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    c.ok(1, "BEGIN").await;
    let evs = c.run(2, &["CALL shop.zz_no_such_procedure()"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{evs:?}");
    c.end_tx(3, true).await;
    let sql = format!("SELECT COUNT(*) FROM (\nSELECT id FROM {}\n) AS datarig_count", t.q());
    assert_eq!(count(&mut c, 4, sql).await, (Ok(5), false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_refuses_and_never_stays_writable() {
    let Some((url, admin)) = urls("a_read_only_session_refuses") else { return };
    let t = Table::make(&admin, "ro", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let proc_name = format!("zz_it_ro_off_{}", std::process::id());
    let mut a = side(&admin).await;
    let _gone = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{proc_name}") };
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{proc_name}")).await.unwrap();
    let make = format!(
        "CREATE PROCEDURE shop.{proc_name}() BEGIN SET SESSION transaction_read_only = OFF; \
         INSERT INTO {} VALUES (1); SET SESSION transaction_read_only = ON; END",
        t.q()
    );
    a.query_drop(tx_names(&admin, &make).await).await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, true, "ro").await;
    // A write is refused before the server sees it (the server's read-only, set up at connect,
    // is the layer behind).
    let evs = c.run(1, &[&format!("INSERT INTO {} VALUES (1)", t.q())]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{evs:?}");
    // The session refuses to ask for read-write.
    let off = tx_names(&url, "SET SESSION transaction_read_only = OFF").await;
    for (id, sql) in [(2, "START TRANSACTION READ WRITE"), (3, off.as_str())] {
        assert!(
            matches!(c.run(id, &[sql]).await.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })),
            "{sql}"
        );
    }
    // What the server's read-only does not stop is refused as the app refuses it: an executable
    // comment, a procedure (this one turns read-only off, writes, and turns it on again, which
    // the server's report after it would not show), turning the session's reports off.
    for (id, sql) in [
        (4, "/*!80000 START TRANSACTION READ WRITE */".to_string()),
        (5, format!("CALL shop.{proc_name}()")),
        (6, "SET SESSION session_track_system_variables = ''".to_string()),
    ] {
        let evs = c.run(id, &[&sql]).await;
        assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{sql}: {evs:?}");
    }
    c.ok(7, "SELECT 1").await;
    a.query_drop(format!("DROP PROCEDURE shop.{proc_name}")).await.unwrap();
    let n: u64 = a.query_first(format!("SELECT COUNT(*) FROM {}", t.q())).await.unwrap().unwrap();
    assert_eq!(n, 0, "nothing was written");
    a.disconnect().await.unwrap();
}

/// Stored functions of `shop` made from the side for a test, named `zz_it_ro<what>_<pid>`, each
/// `(what, characteristics, body)`, with the session's read-only named as the server names it;
/// dropped with the guards, also when the test fails.
async fn functions(admin: &str, made: &[(&str, &str, &str)]) -> (Vec<String>, Vec<Cleanup>) {
    let mut a = side(admin).await;
    let (mut names, mut guards) = (Vec::new(), Vec::new());
    for (what, characteristics, body) in made {
        let name = format!("zz_it_ro{what}_{}", std::process::id());
        guards.push(Cleanup { url: admin.to_string(), sql: format!("DROP FUNCTION IF EXISTS shop.{name}") });
        a.query_drop(format!("DROP FUNCTION IF EXISTS shop.{name}")).await.unwrap();
        let make =
            format!("CREATE FUNCTION shop.{name}() RETURNS INT DETERMINISTIC {characteristics} BEGIN {body} END");
        a.query_drop(tx_names(admin, &make).await).await.unwrap();
        names.push(name);
    }
    a.disconnect().await.unwrap();
    (names, guards)
}

/// The functions a read-only session's environment allows (`read_only_functions`) run on it, and
/// the server still refuses what they write: one that writes fails there, also when it turns
/// the session's read-only off first (in the same statement), the table is unchanged and the
/// session stays read-only. A function the environment does not allow is refused before it is
/// sent (it does not run), and so is an allowed one measured by `EXPLAIN ANALYZE` or a `CALL`.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_runs_allowed_functions_and_the_server_refuses_their_writes() {
    let test = "allowed_functions_run";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "rofn", &["CREATE TABLE {t} (id INT) ENGINE=InnoDB"]).await;
    let q = t.q();
    let (names, _gone) = functions(
        &admin,
        &[
            ("w", "MODIFIES SQL DATA", &format!("INSERT INTO {q} VALUES (1); RETURN 1;")),
            (
                "off",
                "MODIFIES SQL DATA",
                &format!("SET SESSION transaction_read_only = OFF; INSERT INTO {q} VALUES (2); RETURN 2;"),
            ),
            ("r", "READS SQL DATA", &format!("RETURN (SELECT COUNT(*) FROM {q}) + 41;")),
            ("not", "NO SQL", "SET @zz_it_ran = 1; RETURN 7;"),
        ],
    )
    .await;
    let [w, off, r, not] = [&names[0], &names[1], &names[2], &names[3]];
    // A bare entry in other case, one with the database, one in backticks.
    let entries = [r.to_uppercase(), format!("shop.{w}"), format!("`shop`.`{off}`")];
    let allowed = entries.iter().map(|e| AllowedFunction::parse(e).expect(e)).collect();
    let o = opts(SessionRole::Query, test).read_only(true).read_only_functions(allowed);
    let mut c = Conn::open_opts(&url, SessionRole::Query, o).await;
    let ro = tx_names(&url, "SELECT @@SESSION.transaction_read_only").await;
    let one = |evs: &[DbEvent]| page_of(evs).1[0][0].clone();
    // An allowed function that only reads runs, unqualified (the session's database) or not.
    for (id, sql) in [(1, format!("SELECT shop.{r}()")), (2, format!("SELECT {r}()"))] {
        assert_eq!(one(&c.run(id, &[&sql]).await), Some("41".to_string()), "{sql}");
    }
    // An allowed function that writes is sent, and the server refuses its write, also after it
    // turned the session's read-only off: the session stays read-only.
    let refused_there = |evs: &[DbEvent]| matches!(evs.last(), Some(DbEvent::Failed { error: DbError::Server(m), .. }) if m.text.contains("1792"));
    for (id, sql) in
        [(3, format!("SELECT shop.{w}()")), (5, format!("SELECT shop.{off}()")), (7, format!("SELECT shop.{w}()"))]
    {
        let evs = c.run(id, &[&sql]).await;
        assert!(refused_there(&evs), "{sql}: {evs:?}");
        assert_eq!(one(&c.run(id + 1, &[&ro]).await), Some("1".to_string()), "{sql}: still read-only");
    }
    // Not allowed: refused unsent (it did not run); measured, or a procedure: refused unsent too.
    let unsent = |evs: &[DbEvent]| matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. }));
    for (id, sql) in [
        (9, format!("SELECT shop.{not}()")),
        (10, format!("SELECT shop.{r}(), shop.{not}()")),
        (11, format!("EXPLAIN ANALYZE SELECT shop.{r}()")),
        (12, format!("CALL shop.{w}()")),
    ] {
        let evs = c.run(id, &[&sql]).await;
        assert!(unsent(&evs), "{sql}: {evs:?}");
    }
    assert_eq!(one(&c.run(13, &["SELECT @zz_it_ran"]).await), None, "the function not allowed never ran");
    let mut a = side(&admin).await;
    let n: u64 = a.query_first(format!("SELECT COUNT(*) FROM {q}")).await.unwrap().unwrap();
    assert_eq!(n, 0, "nothing was written");
    a.disconnect().await.unwrap();
}

/// An allowed function that turns the session's read-only off writes nothing itself, but the
/// server would take the next statement's writes: the session is rolled back and closed at once
/// (`ReadOnlyLost`), also when the function turned the server's reports off first, so nothing
/// after it runs there.
#[tokio::test(flavor = "multi_thread")]
async fn an_allowed_function_that_turns_read_only_off_ends_the_session() {
    let test = "allowed_function_off";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "rooff", &["CREATE TABLE {t} (id INT) ENGINE=InnoDB"]).await;
    let q = t.q();
    let (names, _gone) = functions(
        &admin,
        &[
            ("only", "NO SQL", "SET SESSION transaction_read_only = OFF; RETURN 3;"),
            (
                "quiet",
                "NO SQL",
                "SET SESSION session_track_system_variables = ''; SET SESSION transaction_read_only = OFF; RETURN 4;",
            ),
            ("w2", "MODIFIES SQL DATA", &format!("INSERT INTO {q} VALUES (1); RETURN 1;")),
        ],
    )
    .await;
    let w = &names[2];
    for (i, f) in names[..2].iter().enumerate() {
        let allowed = [f, w].iter().map(|e| AllowedFunction::parse(e).expect(e)).collect();
        let o = opts(SessionRole::Query, &format!("{test}_{i}")).read_only(true).read_only_functions(allowed);
        let mut c = Conn::open_opts(&url, SessionRole::Query, o).await;
        let sql = format!("SELECT shop.{f}(); SELECT shop.{w}()");
        let evs = c.run(1, &[&format!("SELECT shop.{f}()"), &format!("SELECT shop.{w}()")]).await;
        assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadOnlyLost, .. })), "{sql}: {evs:?}");
        assert!(matches!(
            c.wait(|e| matches!(e, DbEvent::Lost { .. }), 15).await,
            DbEvent::Lost { error: DbError::ReadOnlyLost }
        ));
    }
    let mut a = side(&admin).await;
    let n: u64 = a.query_first(format!("SELECT COUNT(*) FROM {q}")).await.unwrap().unwrap();
    assert_eq!(n, 0, "nothing was written");
    a.disconnect().await.unwrap();
}

/// What the tests of a read-only session's mode read, made from the side in `shop` (named
/// `zz_it_ro<what>_<pid>` and `zz_it_rov<what>_<pid>`, `what` starting with `tag`): a table, and
/// three views that read as one row each, each through a stored function of its own, which the
/// statement's text does not show. The first turns the server's reports of the session's
/// settings off and then the session's read-only off; the second adds a row to the table; the
/// third turns the reports off and sets the next transaction read-write. Dropped with the guards,
/// also when the test fails.
async fn mode_objects(admin: &str, tag: &str) -> (Table, [String; 3], Vec<Cleanup>) {
    let t = Table::make(admin, &format!("ro{tag}"), &["CREATE TABLE {t} (id INT) ENGINE=InnoDB"]).await;
    let q = t.q();
    let (settings, adds, next) = (format!("{tag}s"), format!("{tag}a"), format!("{tag}n"));
    let add = format!("INSERT INTO {q} VALUES (1); RETURN 1;");
    let (names, mut guards) = functions(
        admin,
        &[
            (
                settings.as_str(),
                "NO SQL",
                "SET SESSION session_track_system_variables = ''; SET SESSION transaction_read_only = OFF; RETURN 1;",
            ),
            (adds.as_str(), "MODIFIES SQL DATA", add.as_str()),
            (
                next.as_str(),
                "NO SQL",
                "SET SESSION session_track_system_variables = ''; SET TRANSACTION READ WRITE; RETURN 1;",
            ),
        ],
    )
    .await;
    let mut a = side(admin).await;
    let mut read = Vec::new();
    for f in &names {
        let v = f.replacen("zz_it_ro", "zz_it_rov", 1);
        guards.push(Cleanup { url: admin.to_string(), sql: format!("DROP VIEW IF EXISTS shop.{v}") });
        a.query_drop(format!("CREATE OR REPLACE VIEW shop.{v} AS SELECT shop.{f}() AS x")).await.unwrap();
        read.push(format!("shop.{v}"));
    }
    a.disconnect().await.unwrap();
    let read: [String; 3] = read.try_into().expect("three");
    (t, read, guards)
}

/// The rows of table `q`, counted from the side.
async fn rows_of(admin: &str, q: &str) -> u64 {
    let mut a = side(admin).await;
    let n: u64 = a.query_first(format!("SELECT COUNT(*) FROM {q}")).await.unwrap().unwrap();
    a.disconnect().await.unwrap();
    n
}

/// Whether run events `evs` end with the session not read-only any more.
fn mode_lost(evs: &[DbEvent]) -> bool {
    matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadOnlyLost, .. }))
}

/// Whether session `c` says within `secs` seconds that it is lost for not being read-only any
/// more (`None`: it said nothing more meanwhile; other events are dropped).
async fn lost_within(c: &mut Conn, secs: u64) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(DbEvent::Lost { error })) => return Some(error == DbError::ReadOnlyLost),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

/// On a session `c` still open, from run `id` on: a transaction's end (where MySQL takes the
/// session's read-only for the next transaction), then a row added through view `adds`. A row
/// the table holds after it is one the server took on a read-only session.
async fn then_add(c: &mut Conn, id: u64, adds: &str) {
    c.run(id, &["COMMIT"]).await;
    c.run(id + 1, &[&format!("SELECT * FROM {adds}")]).await;
}

/// A read-only session holds its mode after each statement: a read of a view whose function
/// turns the reports and then the session's read-only off ends the session at once
/// (`ReadOnlyLost`, rolled back and closed), alone or in a run of several, so nothing after it
/// runs there. Without that, MariaDB takes the next statement's write, and MySQL takes it once
/// the transaction ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_holds_its_mode_after_each_statement() {
    let test = "holds_mode";
    let Some((url, admin)) = urls(test) else { return };
    let (t, [settings, adds, _], _gone) = mode_objects(&admin, "hm").await;
    // One statement a run.
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let evs = c.run(1, &[&format!("SELECT * FROM {settings}")]).await;
    let ended = mode_lost(&evs);
    if !ended {
        then_add(&mut c, 2, &adds).await;
    }
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "nothing was written: {evs:?}");
    assert!(ended, "{evs:?}");
    assert!(matches!(
        c.wait(|e| matches!(e, DbEvent::Lost { .. }), 15).await,
        DbEvent::Lost { error: DbError::ReadOnlyLost }
    ));
    // Several in one run: the run stops at the first.
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let read = format!("SELECT * FROM {settings}");
    let add = format!("SELECT * FROM {adds}");
    let evs = c.run(1, &[&read, "COMMIT", &add]).await;
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "nothing was written: {evs:?}");
    assert!(mode_lost(&evs), "{evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Started { index: 1, .. })), "{evs:?}");
}

/// A read of a view whose function turns the reports off and sets the next transaction
/// read-write does not reach that transaction: the session holds its mode after the statement,
/// so the server refuses the next statement's write, and the session stays open. MariaDB takes
/// the setting in a function (every read of the session's read-only still says on); MySQL
/// refuses it there (1568).
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_holds_the_next_transactions_mode() {
    let test = "holds_next";
    let Some((url, admin)) = urls(test) else { return };
    let (t, [_, adds, next], _gone) = mode_objects(&admin, "hn").await;
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let first = c.run(1, &[&format!("SELECT * FROM {next}")]).await;
    assert!(!mode_lost(&first), "{first:?}");
    let evs = c.run(2, &[&format!("SELECT * FROM {adds}")]).await;
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "nothing was written: {first:?} {evs:?}");
    assert!(
        matches!(evs.last(), Some(DbEvent::Failed { error: DbError::Server(m), .. }) if m.text.contains("1792")),
        "{evs:?}"
    );
    c.ok(3, "SELECT 1").await;
}

/// Each way a read-only session reads holds its mode after the read as a run's statement does,
/// when the read reaches a view whose function turns the reports and then the session's
/// read-only off: a statement before the last of a run with rows, a held result read to its
/// end, a plan (which MariaDB works out by reading), a measured plan, an export, and the
/// profile's start-up statements (the session does not open). Nothing after it runs there.
#[tokio::test(flavor = "multi_thread")]
async fn every_read_of_a_read_only_session_holds_its_mode() {
    let test = "every_read_holds";
    let Some((url, admin)) = urls(test) else { return };
    let (t, [settings, adds, _], _gone) = mode_objects(&admin, "er").await;
    let maria = mariadb(&url).await;
    let read = format!("SELECT * FROM {settings}");
    // A statement before the last, with rows.
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let evs = c.run(1, &[&read, "SELECT 1"]).await;
    if !mode_lost(&evs) {
        then_add(&mut c, 2, &adds).await;
    }
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "before the last: {evs:?}");
    assert!(mode_lost(&evs), "before the last: {evs:?}");
    // A held result, read to its end.
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let held = format!(
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {}) \
         SELECT i, (SELECT x FROM {settings}) AS x FROM n",
        PAGE + 10
    );
    let evs = c.run_as(1, &[&held], PagingMode::Hold).await;
    assert!(page_of(&evs).2, "held: {evs:?}");
    c.session.send(DbCommand::FetchMore { id: 1 });
    let ended = lost_within(&mut c, 10).await;
    if ended.is_none() {
        then_add(&mut c, 2, &adds).await;
    }
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "held");
    assert_eq!(ended, Some(true), "held");
    // A plan (whether the server reads to work it out differs by server and version: either way
    // nothing is written after it), and a measured one, which always reads.
    let measured = if maria { format!("ANALYZE {read}") } else { format!("EXPLAIN ANALYZE {read}") };
    for (plan, reads) in [(format!("EXPLAIN {read}"), false), (measured, true)] {
        let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
        let evs = c.run(1, &[&plan]).await;
        if !mode_lost(&evs) {
            then_add(&mut c, 2, &adds).await;
        }
        assert_eq!(rows_of(&admin, &t.q()).await, 0, "{plan}: {evs:?}");
        assert!(mode_lost(&evs) || !reads, "{plan}: {evs:?}");
    }
    // An export.
    let mut c = Conn::open(&url, SessionRole::Query, true, test).await;
    let (sink, mut batches) = tokio::sync::mpsc::channel(4);
    c.session.send(DbCommand::Export {
        id: 1,
        sql: read.clone(),
        guard: datarig_core::driver::ExportGuard::Confirmed,
        sink,
        batch: 100,
    });
    let drain = tokio::spawn(async move { while batches.recv().await.is_some() {} });
    let mut ended = false;
    loop {
        match c.next(30).await {
            DbEvent::Lost { error } => {
                ended = error == DbError::ReadOnlyLost;
                break;
            }
            DbEvent::Exported { .. } => {
                then_add(&mut c, 2, &adds).await;
                break;
            }
            _ => {}
        }
    }
    drain.await.unwrap();
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "export");
    assert!(ended, "export");
    // The profile's start-up statements.
    let started =
        starting(&url, SessionRole::Query, test, true, &[&format!("SET @zz_it_ro = (SELECT x FROM {settings})")]).await;
    let error = match started {
        Ok((mut c, _)) => {
            then_add(&mut c, 1, &adds).await;
            None
        }
        Err(error) => Some(error),
    };
    assert_eq!(rows_of(&admin, &t.q()).await, 0, "start-up");
    assert!(matches!(&error, Some(DbError::Connection(f)) if f.detail.contains("read-only")), "start-up: {error:?}");
}

/// A listing the server cuts at `sql_select_limit` (`SHOW`, `DESCRIBE`) comes whole, last or not,
/// held or not; `SHOW WARNINGS` still lists the statement before.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_is_never_cut_at_a_page() {
    let Some(url) = my_url("a_listing_is_never_cut_at_a_page") else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, "listing").await;
    let mut probe = side(&url).await;
    let all: Vec<(String, String)> = probe.query("SHOW SESSION VARIABLES").await.unwrap();
    probe.disconnect().await.unwrap();
    assert!(all.len() > PAGE + 1, "{}", all.len());
    let rows = |evs: &[DbEvent], index: Option<usize>| -> usize {
        evs.iter()
            .map(|e| match e {
                DbEvent::Page { rows, .. } if index.is_none() => rows.len(),
                DbEvent::StepRows { index: i, rows, .. } if Some(*i) == index => rows.len(),
                _ => 0,
            })
            .sum()
    };
    // After a query set the page limit: last (read on to its end), and before the last.
    c.ok(1, "SELECT 1").await;
    let evs = c.run(2, &["SHOW SESSION VARIABLES"]).await;
    let mut got = rows(&evs, None);
    let mut more = page_of(&evs).2;
    while more {
        c.session.send(DbCommand::FetchMore { id: 2 });
        match c.wait(|e| matches!(e, DbEvent::Page { .. }), 30).await {
            DbEvent::Page { rows, more: m, .. } => (got, more) = (got + rows.len(), m),
            _ => unreachable!(),
        }
    }
    assert_eq!(got, all.len());
    c.ok(3, "SELECT 1").await;
    let evs = c.run(4, &["SHOW SESSION VARIABLES", "SELECT 1"]).await;
    assert_eq!(rows(&evs, Some(0)), all.len(), "{evs:?}");
    let evs = c.run_as(5, &["SELECT 1", "DESCRIBE shop.users", "SELECT 1"], PagingMode::Hold).await;
    assert!(rows(&evs, Some(1)) > 1, "{evs:?}");
    // The warnings of the statement before, not those of a `SET` of the session's.
    let evs = c.run(6, &["SELECT CAST('1a' AS SIGNED)", "SHOW WARNINGS"]).await;
    assert_eq!(rows(&evs, None), 1, "{evs:?}");
}

/// A statement that reads what the one before did reads that, not a `SET` of the session's.
#[tokio::test(flavor = "multi_thread")]
async fn row_count_reads_the_statement_before() {
    let Some((url, admin)) = urls("row_count_reads_the_statement_before") else { return };
    let t = Table::make(&admin, "rowcount", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "rowcount").await;
    let evs =
        c.run(1, &["SELECT 1", &format!("INSERT INTO {} VALUES (1), (2), (3)", t.q()), "SELECT ROW_COUNT()"]).await;
    match evs.last() {
        Some(DbEvent::Page { rows, .. }) => assert_eq!(rows, &vec![vec![Some("3".to_string())]]),
        other => panic!("{other:?}"),
    }
}

/// A dialer whose dials after the first `slow` one take `delay`: a cancel's login that comes late.
struct SlowDialer {
    inner: TcpDialer,
    delay: Duration,
}

impl Dialer for SlowDialer {
    fn dial(
        &self,
        host: &str,
        port: u16,
    ) -> futures::future::BoxFuture<
        'static,
        Result<datarig_core::transport::BoxedStream, datarig_core::transport::DialError>,
    > {
        let first = self.inner.dials.load(std::sync::atomic::Ordering::SeqCst) == 0;
        let (dial, delay) = (self.inner.dial(host, port), if first { Duration::ZERO } else { self.delay });
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            dial.await
        })
    }
}

/// A cancel whose kill comes after its statement ended and another run began stops nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_cancel_does_not_stop_the_next_run() {
    let Some(url) = my_url("a_late_cancel_does_not_stop_the_next_run") else { return };
    let d = Arc::new(SlowDialer { inner: TcpDialer::default(), delay: Duration::from_millis(1500) });
    let (tx, rx) = unbounded_channel();
    let o =
        ConnectOptions::new(PAGE, SessionRole::Query, &tag("latecancel")).dialer(Some(DialerRef(d as Arc<dyn Dialer>)));
    let session = MyDriver.connect(&profile(&url), SessionRole::Query, o, tx);
    let mut c = Conn { session, rx };
    c.wait(|e| matches!(e, DbEvent::Connected), 15).await;
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 1,
        statements: vec!["SELECT SLEEP(0.5)".into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    c.session.cancel();
    c.answer(1).await;
    // The kill's login is still on its way when the next run begins.
    let evs = c.run(2, &["SELECT SLEEP(2.5)"]).await;
    match evs.last() {
        Some(DbEvent::Page { rows, .. }) => assert_eq!(rows, &vec![vec![Some("0".to_string())]], "not stopped"),
        other => panic!("{other:?}"),
    }
}

/// Every row of run `id` in mode `paging` (its pages asked for to the end).
async fn all_rows(c: &mut Conn, id: u64, sql: &str, paging: PagingMode) -> usize {
    let evs = c.run_as(id, &[sql], paging).await;
    let (_, rows, mut more) = page_of(&evs);
    let mut got = rows.len();
    while more {
        c.session.send(DbCommand::FetchMore { id });
        match c.wait(|e| matches!(e, DbEvent::Page { .. } | DbEvent::Failed { .. }), 30).await {
            DbEvent::Page { rows, more: m, .. } => (got, more) = (got + rows.len(), m),
            other => panic!("{other:?}"),
        }
    }
    got
}

/// A locking read is read whole: the page limit would lock fewer rows than it asks for, and
/// leave the rest unread.
#[tokio::test(flavor = "multi_thread")]
async fn a_locking_read_is_read_whole() {
    let Some((url, admin)) = urls("a_locking_read_is_read_whole") else { return };
    let t = numbers(&admin, "locking", 1234).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "locking").await;
    // MariaDB has no `FOR SHARE`.
    let clauses: &[_] = if mariadb(&url).await {
        &[(1, "FOR UPDATE"), (3, "LOCK IN SHARE MODE")]
    } else {
        &[(1, "FOR UPDATE"), (2, "FOR SHARE"), (3, "LOCK IN SHARE MODE")]
    };
    for &(id, clause) in clauses {
        let sql = format!("SELECT id FROM {} {clause}", t.q());
        assert_eq!(all_rows(&mut c, id, &sql, PagingMode::NoHold).await, 1234, "{clause}");
    }
}

/// A column named as a function that reads the statement before is only a name: a held result
/// is never cut at the page limit the session has.
#[tokio::test(flavor = "multi_thread")]
async fn a_column_named_row_count_is_read_whole() {
    let Some((url, admin)) = urls("a_column_named_row_count_is_read_whole") else { return };
    let t = numbers(&admin, "rcname", 1234).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, "rcname").await;
    c.ok(1, &format!("SELECT id FROM {}", t.q())).await;
    let sql = format!("SELECT id AS row_count FROM {}", t.q());
    assert_eq!(all_rows(&mut c, 2, &sql, PagingMode::Hold).await, 1234);
}

/// The structure test `test`'s metadata session reads of `shop.<table>`.
async fn structure_of(
    m: &mut Conn,
    table: &str,
) -> Result<Box<datarig_core::driver::structure::TableStructure>, DbError> {
    m.session.send(DbCommand::LoadStructure { schema: "shop".into(), table: table.into() });
    match m.wait(|e| matches!(e, DbEvent::Structure { .. }), 15).await {
        DbEvent::Structure { schema, table: t, result } => {
            assert_eq!((schema.as_str(), t.as_str()), ("shop", table));
            result
        }
        _ => unreachable!(),
    }
}

/// What metadata session `m` reads of the structure of `schema.<table>`.
async fn structure_in(
    m: &mut Conn,
    schema: &str,
    table: &str,
) -> Result<Box<datarig_core::driver::structure::TableStructure>, DbError> {
    m.session.send(DbCommand::LoadStructure { schema: schema.into(), table: table.into() });
    match m.wait(|e| matches!(e, DbEvent::Structure { schema: s, table: t, .. } if s == schema && t == table), 15).await
    {
        DbEvent::Structure { result, .. } => result,
        _ => unreachable!(),
    }
}

/// A table's structure in one statement: its columns (`AUTO_INCREMENT`, defaults as SQL,
/// generated columns), its primary key, a composite foreign key to a table of another database,
/// its indexes (prefix, descending, functional, full-text, unique), its checks (one the server
/// does not enforce) and its triggers (which call no function); a view; a table that is not
/// there; and a user who may not see the triggers, to whom they are unknown, not none.
#[tokio::test(flavor = "multi_thread")]
async fn the_metadata_session_reads_a_tables_structure() {
    use datarig_core::driver::structure::*;
    let Some((url, admin)) = urls("the_metadata_session_reads_a_tables_structure") else { return };
    let pid = std::process::id();
    let (child, parent, view) =
        (format!("zz_it_child_{pid}"), format!("zz_it_parent_{pid}"), format!("zz_it_view_{pid}"));
    // One statement each, dropped in the reverse order: the view, the table, the one it
    // references.
    let _parent = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS datarig.{parent}") };
    let _child = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS shop.{child}") };
    // The view is in `datarig`: other tests list the views of `shop`.
    let _view = Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS datarig.{view}") };
    let mut a = side(&admin).await;
    // MariaDB has no key on an expression and enforces every check; its binary collation that
    // does not pad is `utf8mb4_nopad_bin`.
    let my = is_mariadb(&mut a).await;
    let (on_expression, exact, loose) = if my {
        ("", "utf8mb4_nopad_bin", "")
    } else {
        ("KEY ix_fn ((upper(name))),", "utf8mb4_0900_bin", " NOT ENFORCED")
    };
    for sql in [
        // The tables that reference it first: the child and the copy made below.
        format!("DROP TABLE IF EXISTS shop.{child}, shop.zz_it_copy_{pid}"),
        format!("DROP TABLE IF EXISTS datarig.{parent}"),
        format!(
            "CREATE TABLE datarig.{parent} (a INT NOT NULL, b VARCHAR(10){} NOT NULL, PRIMARY KEY (a, b))",
            referenced_collation(&mut a).await
        ),
        format!(
            "CREATE TABLE shop.{child} (
               id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
               pa INT, pb VARCHAR(10),
               name VARCHAR(100) NOT NULL DEFAULT 'it''s',
               qty INT NOT NULL DEFAULT 0,
               price DECIMAL(10,2) DEFAULT (1.5),
               created TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
               body TEXT,
               twice INT GENERATED ALWAYS AS (qty * 2) STORED,
               low VARCHAR(100) GENERATED ALWAYS AS (lower(name)) VIRTUAL,
               st ENUM('new', 'it''s') CHARACTER SET latin1 COLLATE latin1_bin,
               raw VARCHAR(4) CHARACTER SET utf8mb4 COLLATE {exact},
               UNIQUE KEY uq_name (name),
               KEY ix_prefix (body(10)),
               KEY ix_desc (qty DESC, name),
               {on_expression}
               FULLTEXT KEY ft_body (body),
               CONSTRAINT zz_it_fk_{pid} FOREIGN KEY (pa, pb) REFERENCES datarig.{parent} (a, b) ON DELETE CASCADE,
               CONSTRAINT zz_it_ck_{pid} CHECK (qty >= 0),
               CONSTRAINT zz_it_loose_{pid} CHECK (price < 1000){loose})"
        ),
        format!(
            "CREATE TRIGGER shop.zz_it_bi_{pid} BEFORE INSERT ON shop.{child} FOR EACH ROW SET NEW.qty = NEW.qty + 0"
        ),
        format!(
            "CREATE TRIGGER shop.zz_it_au_{pid} AFTER UPDATE ON shop.{child} FOR EACH ROW \
             BEGIN DECLARE x INT; SET x = 1; END"
        ),
        format!("CREATE VIEW datarig.{view} AS SELECT id, name FROM shop.{child}"),
    ] {
        a.query_drop(sql).await.unwrap();
    }
    a.disconnect().await.unwrap();

    let mut m = Conn::start(&url, SessionRole::Meta, false, "structure");
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let s = structure_of(&mut m, &child).await.unwrap();
    assert_eq!(s.kind, RelationKind::Table);
    assert_eq!(s.stats(), None, "the estimates are the listing's");
    let cols: Vec<(&str, &str, bool, Option<&str>, &ColumnFill)> = s
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.type_name.as_str(), c.not_null, c.default.as_deref(), &c.fill))
        .collect();
    // MariaDB: an integer's display width, its own spelling of a default and of an expression.
    let (int, bigint) = if my { ("int(11)", "bigint(20) unsigned") } else { ("int", "bigint unsigned") };
    let (price, created, low) = if my {
        ("1.50", "current_timestamp(3) ON UPDATE current_timestamp(3)", "lcase(`name`)")
    } else {
        ("(1.5)", "CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3)", "lower(`name`)")
    };
    assert_eq!(
        cols,
        [
            ("id", bigint, true, None, &ColumnFill::AutoIncrement),
            ("pa", int, false, None, &ColumnFill::Default),
            ("pb", "varchar(10)", false, None, &ColumnFill::Default),
            ("name", "varchar(100)", true, Some("'it''s'"), &ColumnFill::Default),
            ("qty", int, true, Some("0"), &ColumnFill::Default),
            ("price", "decimal(10,2)", false, Some(price), &ColumnFill::Default),
            ("created", "timestamp(3)", true, Some(created), &ColumnFill::Default),
            ("body", "text", false, None, &ColumnFill::Default),
            ("twice", int, false, None, &ColumnFill::Stored("`qty` * 2".into())),
            ("low", "varchar(100)", false, None, &ColumnFill::Virtual(low.into())),
            ("st", "enum('new','it''s')", false, None, &ColumnFill::Default),
            ("raw", "varchar(4)", false, None, &ColumnFill::Default),
        ]
    );
    // Enum labels, and each text column's character set and collation (byte-wise only when
    // binary and without padding).
    let column = |name: &str| s.columns.iter().find(|c| c.name == name).expect(name);
    let collation = |name: &str, charset: &str, deterministic| {
        Some(Collation { name: name.into(), charset: Some(charset.into()), deterministic })
    };
    assert_eq!((column("id").enum_labels.len(), &column("id").collation), (0, &None));
    assert_eq!(column("st").enum_labels, ["new", "it's"]);
    assert_eq!(column("st").collation, collation("latin1_bin", "latin1", false));
    assert_eq!(column("raw").collation, collation(exact, "utf8mb4", true));
    assert_eq!(
        s.primary_key.as_ref().map(|p| (p.name.as_str(), p.columns.clone())),
        Some(("PRIMARY", vec!["id".into()]))
    );
    // MariaDB says the rule left out is `RESTRICT` (as `NO ACTION`, checked at once on InnoDB).
    let (on_update, update) = if my { (FkAction::Restrict, " ON UPDATE RESTRICT") } else { (FkAction::NoAction, "") };
    assert_eq!(
        s.foreign_keys,
        [ForeignKey {
            name: format!("zz_it_fk_{pid}"),
            columns: vec!["pa".into(), "pb".into()],
            ref_schema: "datarig".into(),
            ref_table: parent.clone(),
            ref_columns: vec!["a".into(), "b".into()],
            on_delete: FkAction::Cascade,
            on_update,
            definition: format!(
                "CONSTRAINT zz_it_fk_{pid} FOREIGN KEY (pa, pb) REFERENCES datarig.{parent} (a, b) ON DELETE CASCADE{update}"
            ),
        }]
    );
    let keys = |name: &str| {
        let x = s.indexes.iter().find(|x| x.name == name).unwrap_or_else(|| panic!("{name}: {:?}", s.indexes));
        (x.keys(), x.key_columns.clone(), x.unique, x.method.clone())
    };
    let some = |v: &[&str]| v.iter().map(|c| Some(c.to_string())).collect::<Vec<_>>();
    assert_eq!(keys("PRIMARY"), (vec!["id".into()], some(&["id"]), true, "BTREE".into()));
    assert_eq!(keys("ix_prefix"), (vec!["body(10)".into()], some(&["body"]), false, "BTREE".into()));
    assert_eq!(
        keys("ix_desc"),
        (vec!["qty DESC".into(), "name".into()], some(&["qty", "name"]), false, "BTREE".into())
    );
    if !my {
        assert_eq!(keys("ix_fn"), (vec!["(upper(`name`))".into()], vec![None], false, "BTREE".into()));
    }
    assert_eq!(keys("ft_body"), (vec!["body".into()], some(&["body"]), false, "FULLTEXT".into()));
    assert_eq!(keys("uq_name"), (vec!["name".into()], some(&["name"]), true, "BTREE".into()));
    // The foreign key's own index.
    assert_eq!(keys(&format!("zz_it_fk_{pid}")).0, ["pa", "pb"]);
    let names: Vec<&str> = s.indexes.iter().map(|x| x.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "by name");
    assert_eq!(s.unique_constraints.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["uq_name"]);
    let checks: Vec<(&str, &str, Vec<String>, bool)> =
        s.checks.iter().map(|c| (c.name.as_str(), c.expression.as_str(), c.columns.clone(), c.enforced())).collect();
    assert_eq!(
        checks,
        [
            (format!("zz_it_ck_{pid}").as_str(), "`qty` >= 0", vec!["qty".to_string()], true),
            (format!("zz_it_loose_{pid}").as_str(), "`price` < 1000", vec!["price".to_string()], my),
        ]
    );
    let triggers: Vec<(String, TriggerTiming, Vec<TriggerEvent>, bool, &str)> = s
        .triggers
        .iter()
        .map(|t| (t.name.clone(), t.timing, t.events.clone(), t.for_each_row, t.function.as_str()))
        .collect();
    assert_eq!(
        triggers,
        [
            (format!("zz_it_bi_{pid}"), TriggerTiming::Before, vec![TriggerEvent::Insert], true, ""),
            (format!("zz_it_au_{pid}"), TriggerTiming::After, vec![TriggerEvent::Update], true, ""),
        ],
        "in the order they fire"
    );
    assert!(
        s.triggers[1].definition.ends_with("FOR EACH ROW BEGIN DECLARE x INT; SET x = 1; END"),
        "{}",
        s.triggers[1].definition
    );
    assert!(s.hidden.is_empty());
    // Every definition is MySQL that runs: the indexes and checks on a copy of the table.
    let mut a = side(&admin).await;
    let copy = format!("zz_it_copy_{pid}");
    let _copy = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS shop.{copy}") };
    a.query_drop(format!("DROP TABLE IF EXISTS shop.{copy}")).await.unwrap();
    a.query_drop(format!(
        "CREATE TABLE shop.{copy} (id BIGINT UNSIGNED NOT NULL, name VARCHAR(100) NOT NULL, qty INT, price DECIMAL(10,2), body TEXT)"
    ))
    .await
    .unwrap();
    for x in s
        .indexes
        .iter()
        .filter(|x| ["PRIMARY", "ix_prefix", "ix_desc", "ix_fn", "ft_body", "uq_name"].contains(&x.name.as_str()))
    {
        let sql = x.definition.replace(&format!("shop.{child}"), &format!("shop.{copy}"));
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for c in &s.checks {
        let sql = format!("ALTER TABLE shop.{copy} ADD {}", c.definition.replace("zz_it_", "zz_it_copy_"));
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    a.disconnect().await.unwrap();

    let v = structure_in(&mut m, "datarig", &view).await.unwrap();
    assert_eq!((v.kind, v.stats()), (RelationKind::View, None));
    assert_eq!(v.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
    assert!(v.triggers.is_empty() && v.hidden.is_empty());
    assert_eq!(structure_of(&mut m, &format!("zz_it_none_{pid}")).await, Err(DbError::NotFound));

    // A user who may read the table but not see its triggers.
    let account = Account::make(&admin, "notrig_struct", "BY 'pw'").await.unwrap();
    let mut n = Conn::start(&as_user(&url, &account.name, "pw"), SessionRole::Meta, false, "structure_notrig");
    n.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let hidden = structure_of(&mut n, &child).await.unwrap();
    assert!(hidden.triggers.is_empty());
    assert_eq!(hidden.hidden, [StructureGroup::Triggers], "unknown, not none");
    assert_eq!(hidden.columns.len(), 12);
}

/// Whether table `name` of database `db` is in the server's table cache: a table some session
/// opened since it was flushed (`SHOW OPEN TABLES`). Unlike a count of the tables a session
/// opened, the server's own dictionary tables and other tests' tables do not count; any session
/// that may see the table can have opened it, though (on MariaDB a catalog read opens every
/// table its account may see).
async fn is_open(a: &mut mysql_async::Conn, db: &str, name: &str) -> bool {
    let open: Vec<(String, String, u64, u64)> =
        a.query(format!("SHOW OPEN TABLES FROM {db} LIKE '{name}'")).await.unwrap();
    open.iter().any(|(_, table, _, _)| table == name)
}

/// Held by the tests that read the catalog of every database as the server's administrator
/// while it runs, and by those that need a table no session of another test opens: the tests of
/// this binary run at the same time, and on MariaDB such a read opens every table of the server.
/// Every other test's account sees only `shop` and `datarig`.
static WHOLE_SERVER_CATALOG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Reading a table's structure opens no other table, and on MySQL not the table either (step 1
/// is a guard against that, not a proof: on the metadata session, which is read-only, a read of
/// the estimates did not open a table without cached statistics either), never queues behind another session's metadata lock
/// (held by `LOCK TABLES … WRITE`, or asked for by an `ALTER TABLE` that waits behind a held
/// result) nor waits for any lock, and answers with the structure; no other session waits for a
/// lock of its while it runs, and it keeps none once it has answered (as the server shows them,
/// [`watched`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_structure_read_never_queues_behind_a_metadata_lock_nor_keeps_one() {
    let test = "a_structure_read_never_queues_behind_a_metadata_lock_nor_keeps_one";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "structlock", 200_000).await;
    // Rows wide enough that a held result is more than the network buffers take.
    let mut wide = side(&admin).await;
    wide.query_drop(format!("ALTER TABLE {} MODIFY v VARCHAR(200)", t.q())).await.unwrap();
    wide.query_drop(format!("UPDATE {} SET v = REPEAT('x', 200)", t.q())).await.unwrap();
    wide.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let mut side_admin = side(&admin).await;
    let meta = only_session(&mut side_admin, SessionRole::Meta, test).await;
    let read = |r: Result<Box<datarig_core::driver::structure::TableStructure>, DbError>, columns: usize| {
        let s = r.expect("the structure, never Locked");
        assert_eq!(s.columns.len(), columns);
    };
    // 1. A guard: a new table out of the server's cache, no statistics of it cached, and the
    //    read opens nothing (a read-only session did not open it for its estimates either, so
    //    this does not tell whether they are read). The table and the one read are in a
    //    database of the test's own that only an account of its own may see, read by a
    //    metadata session of that account: the other tests of this binary run at the same time,
    //    and on MariaDB a session of theirs opens every table its account may see when it
    //    reads the catalog.
    let alone = WHOLE_SERVER_CATALOG.lock().await;
    let db = run_database("structopen");
    let _db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    let account = Account::make(&admin, "structopen", "BY 'pw'").await.unwrap();
    for sql in [
        format!("CREATE DATABASE {db}"),
        format!("CREATE TABLE {db}.target (id INT PRIMARY KEY, v VARCHAR(40))"),
        format!("CREATE TABLE {db}.fresh (id INT PRIMARY KEY, v VARCHAR(40))"),
        format!("INSERT INTO {db}.fresh VALUES (1, 'row 1'), (2, 'row 2')"),
        format!("GRANT SELECT ON {db}.* TO '{}'@'%'", account.name),
    ] {
        side_admin.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut g = Conn::start(&as_user(&url, &account.name, "pw"), SessionRole::Meta, false, "structopen");
    // Its own start reads the catalog and the keys of what it may see, the new table too.
    g.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    g.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    side_admin.query_drop(format!("FLUSH TABLES {db}.fresh")).await.unwrap();
    read(structure_in(&mut g, &db, "target").await, 2);
    assert!(!is_open(&mut side_admin, &db, "fresh").await, "flushed");
    read(structure_in(&mut g, &db, "fresh").await, 2);
    if mariadb(&admin).await {
        // MariaDB keeps a table's columns in its definition file only: the catalog opens the
        // table to list them (briefly; steps 2 and 3 show it waits for no lock and keeps none).
        not_on_mariadb(test, "reading a table's columns opens that table's definition there");
    } else {
        assert!(!is_open(&mut side_admin, &db, "fresh").await, "the table was not opened");
    }
    drop(alone);
    // 2. Another session holds `LOCK TABLES … WRITE`, and writes while the read runs.
    let mut lock = side(&admin).await;
    lock.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let locker = u64::from(lock.id());
    let (r, seen) = watched(&admin, meta, &[locker], &t.name, async {
        m.session.send(DbCommand::LoadStructure { schema: "shop".into(), table: t.name.clone() });
        lock.query_drop(format!("INSERT INTO {} VALUES (999999, 'w')", t.q())).await.unwrap();
        match m.wait(|e| matches!(e, DbEvent::Structure { .. }), 10).await {
            DbEvent::Structure { result, .. } => result,
            _ => unreachable!(),
        }
    })
    .await;
    assert!(seen.held_up.is_empty(), "the locking session waited for the read: {:?}", seen.held_up);
    assert!(seen.queued.is_empty(), "the read waited for a lock: {:?}", seen.queued);
    read(r, 2);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    lock.query_drop("UNLOCK TABLES").await.unwrap();
    // 3. A held result keeps a shared lock and an `ALTER TABLE` waits for it.
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = q.run_as(1, &[&format!("SELECT * FROM {}", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let (alter_id, alter) = waiting_alter(&admin, &t.q()).await;
    let (r, seen) = watched(&admin, meta, &[alter_id], &t.name, structure_of(&mut m, &t.name)).await;
    assert!(seen.held_up.is_empty(), "the ALTER waited for the read: {:?}", seen.held_up);
    assert!(seen.queued.is_empty(), "the read queued behind the ALTER: {:?}", seen.queued);
    read(r, 2);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    assert!(alter_waits(&mut side_admin, alter_id).await, "the ALTER still waits for the held result");
    // The ALTER goes through once the held result is stopped: the read held nothing up (the
    // limit only guards against a hang).
    let t1 = Instant::now();
    q.session.send(DbCommand::ClosePortal { id: 1 });
    q.ok(2, "SELECT 1").await;
    assert!(alter.await.unwrap().is_ok());
    assert!(t1.elapsed() < Duration::from_secs(10), "{:?}", t1.elapsed());
    // Read again once nothing is in the way: the new column is there.
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v", "c9"]);
    side_admin.disconnect().await.unwrap();
}

/// Completion's values: an `ENUM` column's, from the `COLUMN_TYPE` the catalog reads (a quote
/// and a backslash in a value as the server writes them there), and those a check lists, from
/// the table's structure (`IN` and an `OR` of `=`, charset introducers and escapes as the server
/// keeps them); the dev database's `shop.orders.status` is an `ENUM`.
#[tokio::test(flavor = "multi_thread")]
async fn enum_and_check_values_for_completion() {
    use datarig_core::sql::values::{CheckValues, check_values};
    let test = "enum_and_check_values_for_completion";
    let Some((url, admin)) = urls(test) else { return };
    let pid = std::process::id();
    let t = Table::make(
        &admin,
        "values",
        &[&format!(
            r#"CREATE TABLE {{t}} (id INT PRIMARY KEY, s ENUM('a', 'it''s', 'b\\c', 'd"q', 'x,y', ''),
               st VARCHAR(20), u VARCHAR(10), n INT,
               CONSTRAINT zz_it_values_st_{pid} CHECK (st IN ('p', 'it''s', 'b\\c')),
               CONSTRAINT zz_it_values_u_{pid} CHECK (u = 'k' OR u = 'm'),
               CONSTRAINT zz_it_values_n_{pid} CHECK (n IN (1, 2)))"#
        )],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    let DbEvent::Catalog(Ok(cat)) = m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await else {
        panic!("catalog failed")
    };
    let values = |table: &str, column: &str| {
        let rel = cat.relations.iter().find(|r| r.schema == "shop" && r.name == table).expect(table);
        rel.columns.iter().find(|c| c.name == column).expect(column).values.as_ref().map(|v| v.to_vec())
    };
    let strings = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(values(&t.name, "s"), Some(strings(&["a", "it's", "b\\c", "d\"q", "x,y", ""])));
    assert_eq!((values(&t.name, "st"), values(&t.name, "n")), (None, None));
    assert_eq!(values("orders", "status"), Some(strings(&["pending", "paid", "shipped", "cancelled"])));
    let st = structure_of(&mut m, &t.name).await.unwrap();
    let mut found = check_values(Dialect::MySql(MySqlMode::default()), &st.checks);
    found.sort_by(|a, b| a.column.cmp(&b.column));
    let v = |column: &str, xs: &[&str]| CheckValues { column: column.into(), values: strings(xs) };
    assert_eq!(found, [v("st", &["p", "it's", "b\\c"]), v("u", &["k", "m"])], "{:?}", st.checks);
}

/// What MySQL keeps of expressions with string literals (a check, a generated column, a
/// functional key, an expression default), keys of other kinds (spatial, invisible, a unique
/// prefix) and an `ON UPDATE` column that is invisible read back as SQL: each definition runs on
/// a copy of the table, which then behaves as the table does.
#[tokio::test(flavor = "multi_thread")]
async fn definitions_with_literals_and_other_keys_run_back() {
    use datarig_core::driver::structure::*;
    let test = "definitions_with_literals_and_other_keys_run_back";
    let Some((url, admin)) = urls(test) else { return };
    if mariadb(&url).await {
        mariadb_definitions_with_literals_run_back(&url, &admin, test).await;
        return;
    }
    let pid = std::process::id();
    let t = Table::make(
        &admin,
        "literals",
        &[&format!(
            r"CREATE TABLE {{t}} (id INT PRIMARY KEY, s VARCHAR(20) DEFAULT (concat('a', '''b')),
               g VARCHAR(40) GENERATED ALWAYS AS (concat(s, 'x''y')) VIRTUAL, QtY INT, b TEXT,
               pt POINT NOT NULL SRID 4326,
               ts TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP INVISIBLE,
               KEY fx ((concat(s, 'q''r'))), UNIQUE KEY uq_pre (b(10)), SPATIAL KEY sp (pt), KEY inv (QtY) INVISIBLE,
               CONSTRAINT zz_it_lit_ck_{pid} CHECK (s <> 'a''b\\c' AND qty > 0))"
        )],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let s = structure_of(&mut m, &t.name).await.unwrap();
    let column = |name: &str| s.columns.iter().find(|c| c.name == name).unwrap();
    assert_eq!(column("s").default.as_deref(), Some(r"(concat(_utf8mb4'a',_utf8mb4'\'b'))"));
    assert_eq!(column("g").fill, ColumnFill::Virtual(r"concat(`s`,_utf8mb4'x\'y')".into()));
    assert_eq!(column("ts").default.as_deref(), Some("CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"));
    let index = |name: &str| s.indexes.iter().find(|x| x.name == name).unwrap();
    assert_eq!(index("fx").columns, [r"(concat(`s`,_utf8mb4'q\'r'))"]);
    assert!(index("uq_pre").unique && !index("uq_pre").constraint);
    assert!(s.unique_constraints.is_empty(), "a unique prefix is no unique column");
    assert_eq!(index("sp").columns, ["pt"]);
    assert!(index("inv").definition.ends_with(" INVISIBLE"), "{}", index("inv").definition);
    let ck = &s.checks[0];
    assert_eq!(ck.expression, r"(`s` <> _utf8mb4'a\'b\\c') and (`qty` > 0)");
    assert_eq!(ck.columns, ["s", "QtY"]);
    // The copy: its columns as the structure has them, then every index and check.
    let copy = Table::make(&admin, "literals_copy", &[]).await;
    let mut a = side(&admin).await;
    let generated = match &column("g").fill {
        ColumnFill::Virtual(e) => e.clone(),
        other => panic!("{other:?}"),
    };
    let create = format!(
        "CREATE TABLE {} (id INT PRIMARY KEY, s VARCHAR(20) DEFAULT {}, \
         g VARCHAR(40) GENERATED ALWAYS AS ({generated}) VIRTUAL, \
         QtY INT, b TEXT, pt POINT NOT NULL SRID 4326, ts TIMESTAMP NULL DEFAULT {})",
        copy.q(),
        column("s").default.as_deref().unwrap(),
        column("ts").default.as_deref().unwrap()
    );
    a.query_drop(&create).await.unwrap_or_else(|e| panic!("{create}: {e}"));
    for x in s.indexes.iter().filter(|x| !x.primary) {
        let sql = x.definition.replace(&t.q(), &copy.q());
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for c in &s.checks {
        let sql = format!("ALTER TABLE {} ADD {}", copy.q(), c.definition.replace("zz_it_lit_", "zz_it_litc_"));
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // It behaves as the table: the default, the generated value, the check on the literal.
    let pt = "ST_GeomFromText('POINT(1 1)', 4326)";
    a.query_drop(format!("INSERT INTO {} (id, QtY, pt) VALUES (1, 1, {pt})", copy.q())).await.unwrap();
    let row: Option<(String, String)> = a.query_first(format!("SELECT s, g FROM {}", copy.q())).await.unwrap();
    assert_eq!(row, Some(("a'b".to_string(), "a'bx'y".to_string())));
    let refused =
        a.query_drop(format!(r"INSERT INTO {} (id, s, QtY, pt) VALUES (2, 'a''b\\c', 1, {pt})", copy.q())).await;
    assert!(matches!(refused, Err(mysql_async::Error::Server(ref e)) if e.code == 3819), "{refused:?}");
    a.disconnect().await.unwrap();
}

/// [`definitions_with_literals_and_other_keys_run_back`] on MariaDB, which keeps an expression
/// as SQL already (its strings escaped with backslashes) and has no reference system on a
/// column, no key on an expression and no invisible key: those are left out.
async fn mariadb_definitions_with_literals_run_back(url: &str, admin: &str, test: &str) {
    use datarig_core::driver::structure::*;
    let pid = std::process::id();
    let t = Table::make(
        admin,
        "literals",
        &[&format!(
            r"CREATE TABLE {{t}} (id INT PRIMARY KEY, s VARCHAR(20) DEFAULT (concat('a', '''b')),
               g VARCHAR(40) GENERATED ALWAYS AS (concat(s, 'x''y')) VIRTUAL, QtY INT, b TEXT,
               pt POINT NOT NULL,
               ts TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP INVISIBLE,
               UNIQUE KEY uq_pre (b(10)), SPATIAL KEY sp (pt),
               CONSTRAINT zz_it_lit_ck_{pid} CHECK (s <> 'a''b\\c' AND qty > 0))"
        )],
    )
    .await;
    let mut m = Conn::start(url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let s = structure_of(&mut m, &t.name).await.unwrap();
    let column = |name: &str| s.columns.iter().find(|c| c.name == name).unwrap();
    assert_eq!(column("s").default.as_deref(), Some(r"concat('a','\'b')"));
    assert_eq!(column("g").fill, ColumnFill::Virtual(r"concat(`s`,'x\'y')".into()));
    assert_eq!(column("ts").default.as_deref(), Some("current_timestamp() ON UPDATE current_timestamp()"));
    let index = |name: &str| s.indexes.iter().find(|x| x.name == name).unwrap();
    assert!(index("uq_pre").unique && !index("uq_pre").constraint);
    assert!(s.unique_constraints.is_empty(), "a unique prefix is no unique column");
    assert_eq!(index("sp").columns, ["pt"]);
    let ck = &s.checks[0];
    assert_eq!(ck.expression, r"`s` <> 'a\'b\\c' and `QtY` > 0");
    assert_eq!(ck.columns, ["s", "QtY"]);
    // The copy: its columns as the structure has them, then every index and check.
    let copy = Table::make(admin, "literals_copy", &[]).await;
    let mut a = side(admin).await;
    let generated = match &column("g").fill {
        ColumnFill::Virtual(e) => e.clone(),
        other => panic!("{other:?}"),
    };
    let create = format!(
        "CREATE TABLE {} (id INT PRIMARY KEY, s VARCHAR(20) DEFAULT {}, \
         g VARCHAR(40) GENERATED ALWAYS AS ({generated}) VIRTUAL, \
         QtY INT, b TEXT, pt POINT NOT NULL, ts TIMESTAMP NULL DEFAULT {})",
        copy.q(),
        column("s").default.as_deref().unwrap(),
        column("ts").default.as_deref().unwrap()
    );
    a.query_drop(&create).await.unwrap_or_else(|e| panic!("{create}: {e}"));
    for x in s.indexes.iter().filter(|x| !x.primary) {
        let sql = x.definition.replace(&t.q(), &copy.q());
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for c in &s.checks {
        let sql = format!("ALTER TABLE {} ADD {}", copy.q(), c.definition.replace("zz_it_lit_", "zz_it_litc_"));
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // It behaves as the table: the default, the generated value, the check on the literal.
    let pt = "ST_GeomFromText('POINT(1 1)')";
    a.query_drop(format!("INSERT INTO {} (id, QtY, pt) VALUES (1, 1, {pt})", copy.q())).await.unwrap();
    let row: Option<(String, String)> = a.query_first(format!("SELECT s, g FROM {}", copy.q())).await.unwrap();
    assert_eq!(row, Some(("a'b".to_string(), "a'bx'y".to_string())));
    let refused =
        a.query_drop(format!(r"INSERT INTO {} (id, s, QtY, pt) VALUES (2, 'a''b\\c', 1, {pt})", copy.q())).await;
    assert!(matches!(refused, Err(mysql_async::Error::Server(ref e)) if e.code == 4025), "{refused:?}");
    a.disconnect().await.unwrap();
}

/// A user whose name holds an `@`, with the `TRIGGER` privilege on a table without triggers:
/// the privilege is found (the grantee's host is after the last `@`), so the empty list is
/// none, not unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_name_with_an_at_sign_finds_its_trigger_privilege() {
    let test = "a_user_name_with_an_at_sign_finds_its_trigger_privilege";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "atsign", 10).await;
    let account = Account::make(&admin, "a@b", "BY 'pw'").await.unwrap();
    let mut a = side(&admin).await;
    a.query_drop(format!("GRANT TRIGGER ON {} TO '{}'@'%'", t.q(), account.name)).await.unwrap();
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&as_user(&url, &account.name, "pw"), SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert!(s.triggers.is_empty());
    assert!(s.hidden.is_empty(), "the privilege is the user's: {:?}", s.hidden);
}

/// A user granted single columns of a table is listed only those: the table's columns are
/// unknown, not those few, so rows that look the same are not taken to be the same. A grant on
/// the table lists them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_granted_column_by_column_has_its_columns_unknown() {
    let test = "a_table_granted_column_by_column_has_its_columns_unknown";
    use datarig_core::driver::structure::StructureGroup;
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "colgrant", 3).await;
    let name = format!("zz_it_colgrant_{}", std::process::id());
    let _drop = Cleanup { url: admin.clone(), sql: format!("DROP USER IF EXISTS '{name}'@'%'") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP USER IF EXISTS '{name}'@'%'")).await.unwrap();
    a.query_drop(format!("CREATE USER '{name}'@'%' IDENTIFIED BY 'pw'")).await.unwrap();
    a.query_drop(format!("GRANT SELECT (id), UPDATE (id) ON {} TO '{name}'@'%'", t.q())).await.unwrap();
    let mut m = Conn::start(&as_user(&url, &name, "pw"), SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id"], "only the granted column");
    assert!(s.hidden.contains(&StructureGroup::Columns), "{:?}", s.hidden);
    // A grant of a table whose name differs in case is another table's (names are compared as
    // stored on a server that keeps their case).
    let (lower,): (i64,) = a.query_first("SELECT @@lower_case_table_names").await.unwrap().unwrap();
    if lower == 0 {
        let upper = format!("shop.{}", t.name.to_uppercase());
        let _upper = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {upper}") };
        a.query_drop(format!("DROP TABLE IF EXISTS {upper}")).await.unwrap();
        a.query_drop(format!("CREATE TABLE {upper} (id INT)")).await.unwrap();
        a.query_drop(format!("GRANT SELECT ON {upper} TO '{name}'@'%'")).await.unwrap();
        let s = structure_of(&mut m, &t.name).await.unwrap();
        assert!(s.hidden.contains(&StructureGroup::Columns), "{:?} {:?}", s.hidden, s.columns);
    }
    // An account whose name differs only in case is another account: its grants, listed to a
    // user who may read `mysql`, are not this user's.
    let twin = name.to_uppercase();
    let _twin = Cleanup { url: admin.clone(), sql: format!("DROP USER IF EXISTS '{twin}'@'%'") };
    a.query_drop(format!("DROP USER IF EXISTS '{twin}'@'%'")).await.unwrap();
    a.query_drop(format!("CREATE USER '{twin}'@'%' IDENTIFIED BY 'pw'")).await.unwrap();
    a.query_drop(format!("GRANT SELECT ON {} TO '{twin}'@'%'", t.q())).await.unwrap();
    a.query_drop(format!("GRANT SELECT ON mysql.* TO '{name}'@'%'")).await.unwrap();
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert!(s.hidden.contains(&StructureGroup::Columns), "{:?} {:?}", s.hidden, s.columns);
    // Of two schema patterns that name the schema the server takes one: the `SELECT` of the
    // other may not hold, so it does not count.
    a.query_drop(format!("GRANT DELETE ON `sho_`.* TO '{name}'@'%'")).await.unwrap();
    a.query_drop(format!("GRANT SELECT ON `s%`.* TO '{name}'@'%'")).await.unwrap();
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert!(s.hidden.contains(&StructureGroup::Columns), "{:?} {:?}", s.hidden, s.columns);
    a.query_drop(format!("GRANT SELECT ON {} TO '{name}'@'%'", t.q())).await.unwrap();
    a.disconnect().await.unwrap();
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    assert!(!s.hidden.contains(&StructureGroup::Columns), "{:?}", s.hidden);
}

// ── DDL ────────────────────────────────────────────────────────────────────

/// The user of the tests' URL (`DATARIG_TEST_MYSQL_URL`) as a definer.
const DEFINER: &str = "`datarig`@`%`";

/// The DDL the metadata session `m` reads of `object`.
async fn ddl_of(
    m: &mut Conn,
    object: datarig_core::driver::ddl::DdlObject,
) -> Result<datarig_core::driver::ddl::DdlSource, DbError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    m.session.send(DbCommand::LoadDdl { id, object });
    match m.wait(|e| matches!(e, DbEvent::Ddl { id: i, .. } if *i == id), 15).await {
        DbEvent::Ddl { result, .. } => result,
        _ => unreachable!(),
    }
}

/// The name and text of a DDL the server wrote.
fn verbatim(r: Result<datarig_core::driver::ddl::DdlSource, DbError>) -> (String, String) {
    match r {
        Ok(datarig_core::driver::ddl::DdlSource::Verbatim { name, text, .. }) => (name, text),
        other => panic!("not the server's text: {other:?}"),
    }
}

/// A database whose name holds braces as the metadata statements write their own places
/// (`{table}`, `{name}`), with a table whose name holds them too and a quote, is read like any
/// other: the table's structure, and its DDL after the lookup of the name typed.
#[tokio::test(flavor = "multi_thread")]
async fn names_with_braces_are_read_like_any_other() {
    let test = "names_with_braces_are_read_like_any_other";
    let Some((_, admin)) = urls(test) else { return };
    // Its metadata session reads the catalog of every database.
    let _alone = WHOLE_SERVER_CATALOG.lock().await;
    let database = run_database("{table}{name}");
    let table = "t {schema} o'k";
    let _drop = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS `{database}`") };
    let mut c = side(&admin).await;
    c.query_drop(format!("CREATE DATABASE `{database}`")).await.unwrap();
    c.query_drop(format!("CREATE TABLE `{database}`.`{table}` (id INT PRIMARY KEY, v VARCHAR(10) NOT NULL)"))
        .await
        .unwrap();
    c.disconnect().await.unwrap();
    let mut m = Conn::start(&admin, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    m.session.send(DbCommand::LoadStructure { schema: database.clone(), table: table.into() });
    let DbEvent::Structure { result, .. } = m.wait(|e| matches!(e, DbEvent::Structure { .. }), 15).await else {
        unreachable!()
    };
    let st = result.expect("the structure");
    assert_eq!(st.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    let typed =
        datarig_core::driver::ddl::DdlObject::Named { name: format!("`{table}`"), schema: Some(database.clone()) };
    let (name, text) = verbatim(ddl_of(&mut m, typed).await);
    assert_eq!(name, format!("{database}.{table}"));
    assert!(text.starts_with(&format!("CREATE TABLE `{table}`")), "{text}");
}

/// Run DDL text `text` as the editor runs it (the statements its splitter finds, `DELIMITER`
/// lines read by it and not sent) on query session `q`: each must succeed.
async fn replay(q: &mut Conn, id: &mut u64, text: &str) {
    let mysql = Dialect::MySql(MySqlMode::default());
    let statements = datarig_core::sql::split::split_in(text, mysql);
    assert!(!statements.is_empty(), "{text}");
    for s in statements {
        *id += 1;
        q.ok(*id, s.body(text)).await;
    }
}

/// The DDL of each kind of object, the server's own text: a table's and a view's (`SHOW CREATE
/// TABLE`, ended with `;`), a trigger's, a procedure's, a function's and an event's (between
/// `DELIMITER` lines), named `database.object`; a name typed bare, qualified or quoted is looked
/// up in the session's database or the one it names. The text of the table, view, trigger and
/// procedure runs again as the editor runs it (on copies with other names) and makes the same
/// objects. A name of a table and a procedure is ambiguous; one of nothing, an object that is
/// not there, is not found; an index and a trigger's function have no DDL of their own here.
#[tokio::test(flavor = "multi_thread")]
async fn the_metadata_session_shows_the_servers_ddl() {
    use datarig_core::driver::ddl::{DdlObject, ObjectKind};
    let test = "the_metadata_session_shows_the_servers_ddl";
    let Some((url, admin)) = urls(test) else { return };
    let b = format!("zz_it_ddl_{}", std::process::id());
    // Dropped also when the test fails (a table's triggers with it). The views are in `datarig`:
    // other tests list the views of `shop`.
    let mut guards = Vec::new();
    for (what, name) in [
        ("TABLE", format!("shop.{b}")),
        ("TABLE", format!("shop.{b}c")),
        ("VIEW", format!("datarig.{b}_v")),
        ("VIEW", format!("datarig.{b}_vc")),
        ("PROCEDURE", format!("shop.{b}")),
        ("PROCEDURE", format!("shop.{b}_p")),
        ("PROCEDURE", format!("shop.{b}_pc")),
        ("PROCEDURE", format!("shop.{b}_h")),
        ("FUNCTION", format!("shop.{b}_f")),
        ("EVENT", format!("shop.{b}_e")),
    ] {
        guards.push(Cleanup { url: admin.clone(), sql: format!("DROP {what} IF EXISTS {name}") });
    }
    let mut a = side(&admin).await;
    // MariaDB keeps a trigger's statement as typed: typed there in `shop`, its names quoted.
    let my = is_mariadb(&mut a).await;
    if my {
        a.query_drop("USE shop").await.unwrap();
    }
    let at = if my { String::new() } else { "shop.".to_string() };
    for sql in [
        format!("DROP TABLE IF EXISTS shop.{b}c, shop.{b}"),
        format!("DROP PROCEDURE IF EXISTS shop.{b}"),
        format!("DROP PROCEDURE IF EXISTS shop.{b}_p"),
        format!("DROP PROCEDURE IF EXISTS shop.{b}_pc"),
        format!("DROP PROCEDURE IF EXISTS shop.{b}_h"),
        format!("DROP FUNCTION IF EXISTS shop.{b}_f"),
        format!(
            "CREATE TABLE shop.{b} (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, \
             name VARCHAR(40) NOT NULL DEFAULT 'a;b' COMMENT 'it''s; \"quoted\"', \
             twice INT GENERATED ALWAYS AS (CHAR_LENGTH(name) * 2) STORED, \
             KEY ix_name (name(8), id DESC)) COMMENT 'x;y'"
        ),
        format!("CREATE VIEW datarig.{b}_v AS SELECT id, CONCAT(name, ';') AS n FROM shop.{b} WHERE name <> ';'"),
        format!(
            "CREATE TRIGGER {at}{} BEFORE INSERT ON {at}{} FOR EACH ROW BEGIN \
             SET NEW.name = CONCAT(NEW.name, ';;'); -- a comment; with a ;\n SET NEW.name = UPPER(NEW.name); END",
            typed(my, &format!("{b}_bi")),
            typed(my, &b)
        ),
        // The session's user is their definer: it may see their text.
        format!("CREATE DEFINER = {DEFINER} PROCEDURE shop.{b}_p(IN a INT) BEGIN SELECT a; SELECT ';', a + 1; END"),
        format!(
            "CREATE DEFINER = {DEFINER} FUNCTION shop.{b}_f(a INT) RETURNS INT DETERMINISTIC BEGIN RETURN a + 1; END"
        ),
        format!("CREATE EVENT shop.{b}_e ON SCHEDULE EVERY 1 DAY DISABLE DO BEGIN SELECT 1; END"),
        format!("CREATE PROCEDURE shop.{b}() SELECT 1"),
        // Another's: the session's user may run it, not see it.
        format!("CREATE PROCEDURE shop.{b}_h() SELECT 1"),
    ] {
        a.query_drop(sql).await.unwrap();
    }
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let shop = || "shop".to_string();
    let named =
        |name: &str, schema: Option<&str>| DdlObject::Named { name: name.into(), schema: schema.map(Into::into) };

    let (name, table) = verbatim(ddl_of(&mut m, DdlObject::Relation { schema: shop(), name: b.clone() }).await);
    assert_eq!(name, format!("shop.{b}"));
    assert!(table.starts_with(&format!("CREATE TABLE `{b}` (\n")), "{table}");
    assert!(table.ends_with(" COMMENT='x;y';\n"), "{table}");
    assert!(table.contains("KEY `ix_name` (`name`(8),`id` DESC)"), "{table}");
    let datarig = || "datarig".to_string();
    let (name, view) =
        verbatim(ddl_of(&mut m, DdlObject::Relation { schema: datarig(), name: format!("{b}_v") }).await);
    assert_eq!(name, format!("datarig.{b}_v"));
    assert!(view.starts_with("CREATE ALGORITHM=UNDEFINED DEFINER="), "{view}");
    // Read in its own database: its own name bare, the table of another database qualified.
    assert!(view.contains(&format!(" VIEW `{b}_v` AS select ")) && view.ends_with(";\n"), "{view}");
    assert!(view.contains(&format!(" from `shop`.`{b}` ")), "{view}");
    let trigger = DdlObject::Trigger { schema: shop(), table: b.clone(), name: format!("{b}_bi") };
    let (name, trig) = verbatim(ddl_of(&mut m, trigger).await);
    assert_eq!(name, format!("shop.{b}.{b}_bi"), "a trigger is named with its table");
    assert!(trig.starts_with("DELIMITER ;;\nCREATE DEFINER="), "{trig}");
    assert!(trig.contains(&format!(" TRIGGER `{b}_bi` BEFORE INSERT ON `{b}` FOR EACH ROW BEGIN")), "{trig}");
    assert!(trig.ends_with(" END\n;;\nDELIMITER ;\n"), "{trig}");
    let (name, proc) = verbatim(ddl_of(&mut m, named(&format!("{b}_p"), Some("shop"))).await);
    assert_eq!(name, format!("shop.{b}_p()"), "a routine is named as one");
    assert!(proc.starts_with("DELIMITER ;;\nCREATE DEFINER=") && proc.ends_with(" END\n;;\nDELIMITER ;\n"), "{proc}");
    assert!(proc.contains(&format!(" PROCEDURE `{b}_p`(IN a INT)")), "{proc}");
    let (name, func) =
        verbatim(ddl_of(&mut m, named(&format!("shop.{}", format!("{b}_f").to_uppercase()), None)).await);
    assert_eq!(name, format!("shop.{b}_f()"), "a routine's name is the same in any case");
    assert!(func.contains(&format!(" FUNCTION `{b}_f`(a INT) RETURNS int")), "{func}");
    let (name, event) = verbatim(ddl_of(&mut m, named(&format!("`{b}_e`"), None)).await);
    assert_eq!(name, format!("shop.{b}_e (event)"), "in the database the session opened in");
    assert!(
        event.contains(&format!(" EVENT `{b}_e` ON SCHEDULE EVERY 1 DAY")) && event.ends_with(";;\nDELIMITER ;\n"),
        "{event}"
    );
    // The same objects through `:ddl name`.
    assert_eq!(verbatim(ddl_of(&mut m, named(&format!("{b}_v"), Some("datarig"))).await).1, view);
    // A table and a view are one kind to a kind word.
    assert_eq!(verbatim(ddl_of(&mut m, named(&format!("table {b}_v"), Some("datarig"))).await).1, view);
    assert_eq!(verbatim(ddl_of(&mut m, named(&format!("view {b}"), Some("shop"))).await).1, table);
    assert_eq!(verbatim(ddl_of(&mut m, named(&format!("`shop`.`{b}_bi`"), None)).await).1, trig);
    let elsewhere = ddl_of(&mut m, named(&format!("{b}_p"), Some("datarig"))).await;
    assert_eq!(elsewhere, Err(DbError::NotFound), "looked up in the database it is given");
    // Ambiguous, not there, none of its own.
    assert_eq!(
        ddl_of(&mut m, named(&b, Some("shop"))).await,
        Err(DbError::Ambiguous(vec![ObjectKind::Table, ObjectKind::Procedure]))
    );
    // MariaDB from 11.3 on lets a user with every privilege on the database see its routines'
    // text (the privilege SHOW CREATE ROUTINE); an older one hides it, as MySQL does.
    let hidden = ddl_of(&mut m, named(&format!("{b}_h"), Some("shop"))).await;
    if my && !mariadb_older_than(&url, 11, 3).await {
        assert!(verbatim(hidden).1.contains(&format!(" PROCEDURE `{b}_h`()")));
    } else {
        assert_eq!(hidden, Err(DbError::DefinitionHidden));
    }
    for object in [
        named("zz_it_nothing_here", Some("shop")),
        named("zz_it_no_db.x", None),
        DdlObject::Relation { schema: shop(), name: "zz_it_nothing_here".into() },
        DdlObject::Trigger { schema: shop(), table: b.clone(), name: "zz_it_nothing_here".into() },
    ] {
        assert_eq!(ddl_of(&mut m, object.clone()).await, Err(DbError::NotFound), "{object:?}");
    }
    assert_eq!(ddl_of(&mut m, named("a.b.c", None)).await, Err(DbError::NotAName));
    // A database the user may not see: the server says so, as it would of one that is not there.
    let denied = ddl_of(&mut m, DdlObject::Relation { schema: "zz_it_no_db".into(), name: "x".into() }).await;
    assert!(matches!(&denied, Err(DbError::Server(e)) if e.starts_with("ERROR 1044 ")), "{denied:?}");
    for object in [
        DdlObject::Index { schema: shop(), name: "ix_name".into() },
        DdlObject::TriggerFunction { schema: shop(), table: b.clone(), trigger: format!("{b}_bi") },
    ] {
        assert_eq!(ddl_of(&mut m, object).await, Err(DbError::NotSupported));
    }

    // Run again under other names, as the editor runs it: the same objects.
    let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
    let mut id = 0;
    let rename = |text: &str, from: &[(String, String)]| {
        from.iter().fold(text.to_string(), |t, (a, b)| t.replace(&format!("`{a}`"), &format!("`{b}`")))
    };
    let copies = [
        (b.clone(), format!("{b}c")),
        (format!("{b}_v"), format!("{b}_vc")),
        (format!("{b}_bi"), format!("{b}_bic")),
        (format!("{b}_p"), format!("{b}_pc")),
    ];
    // Each in its own database, as `o` opens a console.
    for text in [&table, &trig, &proc] {
        replay(&mut q, &mut id, &rename(text, &copies)).await;
    }
    let mut qd = Conn::open(&in_database(&admin, "datarig"), SessionRole::Query, false, test).await;
    replay(&mut qd, &mut id, &rename(&view, &copies)).await;
    let again = |name: String| DdlObject::Relation { schema: shop(), name };
    assert_eq!(verbatim(ddl_of(&mut m, again(format!("{b}c"))).await).1, rename(&table, &copies));
    let view_copy = DdlObject::Relation { schema: datarig(), name: format!("{b}_vc") };
    assert_eq!(verbatim(ddl_of(&mut m, view_copy).await).1, rename(&view, &copies));
    let trigger = DdlObject::Trigger { schema: shop(), table: format!("{b}c"), name: format!("{b}_bic") };
    assert_eq!(verbatim(ddl_of(&mut m, trigger).await).1, rename(&trig, &copies));
    assert_eq!(verbatim(ddl_of(&mut m, named(&format!("{b}_pc"), Some("shop"))).await).1, rename(&proc, &copies));
    // The copied trigger and procedure work.
    q.ok(100, &format!("INSERT INTO {b}c (name) VALUES ('x')")).await;
    let evs = q.run(101, &[&format!("SELECT name FROM {b}c")]).await;
    assert_eq!(page_of(&evs).1[0][0].as_deref(), Some("X;;"));
}

/// A DDL read behind another session's metadata lock never holds that session up and keeps no
/// metadata lock once it has answered. `SHOW CREATE TABLE` of a table, of a view over it and of a
/// view over that view (and a view by name) answers with the DDL without waiting for any lock,
/// whether the table is held with `LOCK TABLES … WRITE` or an `ALTER TABLE` waits behind a held
/// result's shared lock. `SHOW CREATE TRIGGER` opens the trigger's table: it answers under
/// `LOCK TABLES`, and is `Locked` after the session's lock wait behind the waiting `ALTER`, which
/// still waits after it (as the server shows them, [`watched`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_ddl_read_never_queues_behind_a_metadata_lock_nor_keeps_one() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_ddl_read_never_queues_behind_a_metadata_lock_nor_keeps_one";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "ddllock", 200_000).await;
    let (view, view2, trigger) = (format!("{}_v", t.name), format!("{}_vv", t.name), format!("{}_bi", t.name));
    // The views are in `datarig`: other tests list the views of `shop`.
    let _view2 = Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS datarig.{view2}") };
    let _view = Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS datarig.{view}") };
    let mut wide = side(&admin).await;
    wide.query_drop(format!("ALTER TABLE {} MODIFY v VARCHAR(200)", t.q())).await.unwrap();
    wide.query_drop(format!("UPDATE {} SET v = REPEAT('x', 200)", t.q())).await.unwrap();
    wide.query_drop(format!("CREATE VIEW datarig.{view} AS SELECT id FROM {}", t.q())).await.unwrap();
    wide.query_drop(format!("CREATE VIEW datarig.{view2} AS SELECT id FROM datarig.{view}")).await.unwrap();
    let body = "BEGIN SET NEW.v = CONCAT(NEW.v, ';'); END";
    wide.query_drop(format!("CREATE TRIGGER shop.{trigger} BEFORE INSERT ON {} FOR EACH ROW {body}", t.q()))
        .await
        .unwrap();
    wide.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let mut side_admin = side(&admin).await;
    let meta = only_session(&mut side_admin, SessionRole::Meta, test).await;
    let relation = |schema: &str, name: &str| DdlObject::Relation { schema: schema.into(), name: name.into() };
    let trigger = DdlObject::Trigger { schema: "shop".into(), table: t.name.clone(), name: trigger.clone() };
    let relations = [
        relation("shop", &t.name),
        relation("datarig", &view),
        relation("datarig", &view2),
        DdlObject::Named { name: view.clone(), schema: Some("datarig".into()) },
    ];
    /// Read each of `objects`: each answers with its DDL, or (`locked`) `Locked`; no metadata
    /// lock stays.
    async fn reads(m: &mut Conn, admin: &mut mysql_async::Conn, meta: u64, objects: &[DdlObject], locked: bool) {
        for object in objects {
            let r = ddl_of(m, object.clone()).await;
            if locked {
                assert_eq!(r, Err(DbError::Locked), "{object:?}");
            } else {
                assert!(verbatim(r).1.contains("CREATE "), "{object:?}");
            }
            assert_eq!(metadata_locks_of(admin, meta).await, 0, "{object:?}: no lock kept");
        }
    }
    // 1. Another session holds `LOCK TABLES … WRITE`, and writes after the reads.
    let mut lock = side(&admin).await;
    lock.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let locker = u64::from(lock.id());
    let ((), seen) = watched(&admin, meta, &[locker], &t.name, async {
        reads(&mut m, &mut side_admin, meta, &relations, false).await;
        reads(&mut m, &mut side_admin, meta, std::slice::from_ref(&trigger), false).await;
        lock.query_drop(format!("INSERT INTO {} VALUES (999999, 'w')", t.q())).await.unwrap();
    })
    .await;
    assert!(seen.held_up.is_empty(), "the locking session waited for a read: {:?}", seen.held_up);
    assert!(seen.queued.is_empty(), "a read waited for a lock: {:?}", seen.queued);
    lock.query_drop("UNLOCK TABLES").await.unwrap();
    // 2. A held result keeps a shared lock and an `ALTER TABLE` waits for it.
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = q.run_as(1, &[&format!("SELECT * FROM {}", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let (alter_id, alter) = waiting_alter(&admin, &t.q()).await;
    // `SHOW CREATE TABLE` takes a high-priority shared lock for the moment it reads, granted past
    // the waiting ALTER (which waits for the held result whatever the read does) and gone once it
    // has answered: the read never queues, keeps nothing, and the only lock of its the ALTER can
    // be seen behind is that one, never a shared read or write lock or a stronger one.
    let ((), seen) = watched(&admin, meta, &[alter_id], &t.name, async {
        reads(&mut m, &mut side_admin, meta, &relations, false).await;
    })
    .await;
    assert!(
        seen.held_up.iter().all(|w| w.ends_with(": ours SHARED_HIGH_PRIO GRANTED")),
        "the ALTER waited for a lock of a read: {:?}",
        seen.held_up
    );
    assert!(seen.queued.is_empty(), "a read queued behind the ALTER: {:?}", seen.queued);
    // MariaDB reads a trigger's text without opening its table: there it answers.
    let opens_table = !is_mariadb(&mut side_admin).await;
    let ((), seen) = watched(&admin, meta, &[alter_id], &t.name, async {
        reads(&mut m, &mut side_admin, meta, std::slice::from_ref(&trigger), opens_table).await;
    })
    .await;
    // The trigger's read waits its lock wait (2 s) and gives up; the ALTER never waits for it.
    assert!(seen.held_up.is_empty(), "the ALTER waited for the trigger's read: {:?}", seen.held_up);
    assert!(alter_waits(&mut side_admin, alter_id).await, "the ALTER still waits, for the held result only");
    // The ALTER goes through once the held result is stopped: the reads held nothing up (the
    // limit only guards against a hang).
    let t1 = Instant::now();
    q.session.send(DbCommand::ClosePortal { id: 1 });
    q.ok(2, "SELECT 1").await;
    assert!(alter.await.unwrap().is_ok());
    assert!(t1.elapsed() < Duration::from_secs(10), "{:?}", t1.elapsed());
    // Read again once nothing is in the way: the new column is there, the trigger is read.
    let ddl = ddl_of(&mut m, relations[0].clone()).await;
    // MariaDB keeps an integer's display width.
    let c9 = if opens_table { "`c9` int DEFAULT NULL" } else { "`c9` int(11) DEFAULT NULL" };
    assert!(verbatim(ddl).1.contains(c9));
    assert!(verbatim(ddl_of(&mut m, trigger).await).1.contains("CREATE "));
    side_admin.disconnect().await.unwrap();
}

/// A user without the privileges to see an object's definition hears the server's own message
/// (a trigger's needs `TRIGGER`), or that the definition is hidden from it (a routine it may run
/// but not see).
#[tokio::test(flavor = "multi_thread")]
async fn a_ddl_the_user_may_not_see_says_why() {
    use datarig_core::driver::ddl::{DdlObject, RoutineKind};
    let test = "a_ddl_the_user_may_not_see_says_why";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "ddlpriv", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let (trigger, proc) = (format!("{}_bi", t.name), format!("{}_p", t.name));
    let _proc = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{proc}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("CREATE TRIGGER shop.{trigger} BEFORE INSERT ON {} FOR EACH ROW SET NEW.id = NEW.id", t.q()))
        .await
        .unwrap();
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{proc}")).await.unwrap();
    a.query_drop(format!("CREATE PROCEDURE shop.{proc}() SELECT 1")).await.unwrap();
    let account = Account::make(&admin, "ddlpriv", "BY 'pw'").await.unwrap();
    a.query_drop(format!("GRANT EXECUTE ON PROCEDURE shop.{proc} TO '{}'@'%'", account.name)).await.unwrap();
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&as_user(&url, &account.name, "pw"), SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let r = ddl_of(&mut m, DdlObject::Trigger { schema: "shop".into(), table: t.name.clone(), name: trigger }).await;
    assert!(matches!(&r, Err(DbError::Server(e)) if e.contains("the TRIGGER privilege")), "{r:?}");
    let r = ddl_of(&mut m, DdlObject::Named { name: proc.clone(), schema: None }).await;
    assert_eq!(r, Err(DbError::DefinitionHidden));
    // It is listed all the same, and its definition is not shown from there either.
    let listed = routines_of(&mut m, "shop").await.expect("the routines");
    assert_eq!(listed.procedures.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), [proc.as_str()]);
    assert_eq!(ddl_of(&mut m, routine("shop", &proc, RoutineKind::Procedure)).await, Err(DbError::DefinitionHidden));
    // Its table it may read: shown.
    let r = ddl_of(&mut m, DdlObject::Relation { schema: "shop".into(), name: t.name.clone() }).await;
    assert!(verbatim(r).1.starts_with("CREATE TABLE "));
}

/// The routines of database `schema`, read by metadata session `m`.
async fn routines_of(m: &mut Conn, schema: &str) -> Result<datarig_core::driver::SchemaRoutines, DbError> {
    m.session.send(DbCommand::LoadRoutines { schema: schema.into() });
    match m.wait(|e| matches!(e, DbEvent::Routines { schema: s, .. } if s == schema), 15).await {
        DbEvent::Routines { result, .. } => result,
        other => panic!("{other:?}"),
    }
}

fn routine(
    schema: &str,
    name: &str,
    kind: datarig_core::driver::ddl::RoutineKind,
) -> datarig_core::driver::ddl::DdlObject {
    datarig_core::driver::ddl::DdlObject::Routine { schema: schema.into(), name: name.into(), kind, args: None }
}

/// A database's procedures and functions, apart and by name: one of each with the same name
/// opens as the kind asked for. A table is none, nor a MariaDB package. The list and the
/// definition do not wait while a `DROP PROCEDURE` waits for a transaction that called it.
#[tokio::test(flavor = "multi_thread")]
async fn routines_and_the_definition_of_each_kind() {
    use datarig_core::driver::ddl::RoutineKind::{Function, Procedure};
    let test = "routines_and_the_definition_of_each_kind";
    let Some((_, admin)) = urls(test) else { return };
    let db = format!("zz_it_routines_{}", std::process::id());
    let _db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    let mut a = side(&admin).await;
    let maria = is_mariadb(&mut a).await;
    for sql in [
        format!("DROP DATABASE IF EXISTS {db}"),
        format!("CREATE DATABASE {db}"),
        format!("CREATE TABLE {db}.twin (id INT)"),
        format!("CREATE PROCEDURE {db}.twin() SELECT 'the procedure'"),
        format!("CREATE FUNCTION {db}.twin() RETURNS INT DETERMINISTIC RETURN 42"),
        format!("CREATE PROCEDURE {db}.`Odd ``name`(IN a INT) SELECT a"),
        format!("CREATE FUNCTION {db}.area(w INT, h INT) RETURNS INT DETERMINISTIC RETURN w * h"),
    ] {
        a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    if maria {
        for sql in [
            "SET sql_mode = 'ORACLE'".to_string(),
            format!("CREATE PACKAGE {db}.pack AS PROCEDURE p1(a INT); END"),
            format!("CREATE PACKAGE BODY {db}.pack AS PROCEDURE p1(a INT) AS BEGIN SELECT a; END; END"),
            "SET sql_mode = DEFAULT".to_string(),
        ] {
            a.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    let mut m = Conn::start(&admin, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let names = |r: &[datarig_core::driver::Routine]| r.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
    let r = routines_of(&mut m, &db).await.expect("the routines");
    assert_eq!(
        (names(&r.procedures), names(&r.functions)),
        (vec!["Odd `name".to_string(), "twin".to_string()], vec!["area".to_string(), "twin".to_string()])
    );
    let text = verbatim(ddl_of(&mut m, routine(&db, "twin", Procedure)).await).1;
    assert!(text.contains("SELECT 'the procedure'"), "{text}");
    let text = verbatim(ddl_of(&mut m, routine(&db, "twin", Function)).await).1;
    assert!(text.contains("RETURN 42"), "{text}");
    assert!(verbatim(ddl_of(&mut m, routine(&db, "Odd `name", Procedure)).await).1.contains("SELECT a"));
    for (name, kind) in [("area", Procedure), ("gone", Function), ("pack", Procedure)] {
        assert_eq!(ddl_of(&mut m, routine(&db, name, kind)).await, Err(DbError::NotFound), "{name}");
    }
    assert_eq!(routines_of(&mut m, "zz_it_no_such_db").await, Ok(Default::default()));

    // A transaction that called it, and a drop that waits for it (MariaDB drops it at once).
    let mut caller = side(&admin).await;
    caller.query_drop("START TRANSACTION").await.unwrap();
    caller.query_drop(format!("CALL {db}.twin()")).await.unwrap();
    let sql = format!("DROP PROCEDURE {db}.twin");
    let dropping = tokio::spawn(async move { a.query_drop(sql).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let began = Instant::now();
    let r = routines_of(&mut m, &db).await.expect("the routines, beside the drop");
    let text = ddl_of(&mut m, routine(&db, "twin", Procedure)).await;
    assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
    assert_eq!(names(&r.functions), ["area", "twin"]);
    // Listed and shown while it is there; not found once it is gone: never anything else.
    assert!(matches!(text, Ok(_) | Err(DbError::NotFound)), "{text:?}");
    caller.query_drop("COMMIT").await.unwrap();
    dropping.await.unwrap().unwrap();
    assert_eq!(names(&routines_of(&mut m, &db).await.unwrap().procedures), ["Odd `name"]);
    assert_eq!(ddl_of(&mut m, routine(&db, "twin", Procedure)).await, Err(DbError::NotFound));
}

/// A trigger's or a routine's body of one statement may end in a comment (`-- note`, `# note`): the
/// server keeps it when the client sends it (not after a compound body's `END`). The DDL ends the
/// statement on a line of its own, so the comment does not swallow the end, and the text runs again
/// as the editor runs it (on copies) and makes the same objects (without that last comment, which
/// the editor does not send).
#[tokio::test(flavor = "multi_thread")]
async fn a_body_ending_in_a_comment_runs_again() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_body_ending_in_a_comment_runs_again";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "ddlnote", &["CREATE TABLE {t} (id INT PRIMARY KEY, v VARCHAR(20))"]).await;
    let (trigger, proc) = (format!("{}_bi", t.name), format!("{}_p", t.name));
    let _procs = [proc.clone(), format!("{proc}c")]
        .map(|p| Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") });
    // The query session sends the text as it is, comments too.
    let mut a = side(&admin).await;
    for p in [&proc, &format!("{proc}c")] {
        a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    }
    a.disconnect().await.unwrap();
    let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
    let my = mariadb(&url).await;
    let made_trigger = format!(
        "CREATE TRIGGER {} BEFORE INSERT ON {} FOR EACH ROW SET NEW.v = 'x;' -- note",
        typed(my, &trigger),
        typed(my, &t.name)
    );
    q.ok(1, &made_trigger).await;
    q.ok(2, &format!("CREATE DEFINER = {DEFINER} PROCEDURE {proc}() SELECT 1 # note")).await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let of_trigger = |name: String| DdlObject::Trigger { schema: "shop".into(), table: t.name.clone(), name };
    let of_proc = |name: String| DdlObject::Named { name, schema: Some("shop".into()) };
    let (_, trig) = verbatim(ddl_of(&mut m, of_trigger(trigger.clone())).await);
    assert!(trig.ends_with(" SET NEW.v = 'x;' -- note\n;;\nDELIMITER ;\n"), "{trig}");
    let (_, routine) = verbatim(ddl_of(&mut m, of_proc(proc.clone())).await);
    assert!(routine.ends_with("\nSELECT 1 # note\n;;\nDELIMITER ;\n"), "{routine}");
    let mut id = 10;
    let copy = |text: &str, name: &str| text.replace(&format!("`{name}`"), &format!("`{name}c`"));
    replay(&mut q, &mut id, &copy(&trig, &trigger)).await;
    replay(&mut q, &mut id, &copy(&routine, &proc)).await;
    // The same objects; the editor sends a statement without its last comment.
    let (trig_copy, routine_copy) = (copy(&trig, &trigger), copy(&routine, &proc));
    let trig_copy = trig_copy.replace(" -- note\n", "\n");
    assert_eq!(verbatim(ddl_of(&mut m, of_trigger(format!("{trigger}c"))).await).1, trig_copy);
    let routine_copy = routine_copy.replace(" # note\n", "\n");
    assert_eq!(verbatim(ddl_of(&mut m, of_proc(format!("{proc}c"))).await).1, routine_copy);
}

/// A routine made under another `sql_mode` than the metadata session's (here
/// `NO_BACKSLASH_ESCAPES`, which changes how its strings read) says so in a comment line first;
/// one made under the session's mode does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_routines_own_sql_mode_is_said_when_it_differs() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_routines_own_sql_mode_is_said_when_it_differs";
    let Some((url, admin)) = urls(test) else { return };
    let (odd, plain) =
        (format!("zz_it_ddlmode_{}", std::process::id()), format!("zz_it_ddlmode_{}_d", std::process::id()));
    let _procs = [odd.clone(), plain.clone()]
        .map(|p| Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") });
    let mut a = side(&admin).await;
    for p in [&odd, &plain] {
        a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    }
    a.disconnect().await.unwrap();
    let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
    q.ok(1, &format!("CREATE DEFINER = {DEFINER} PROCEDURE {plain}() SELECT 'a\\\\b'")).await;
    q.ok(2, "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',NO_BACKSLASH_ESCAPES')").await;
    q.ok(3, &format!("CREATE DEFINER = {DEFINER} PROCEDURE {odd}() SELECT 'a\\b'")).await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let of = |name: &String| DdlObject::Named { name: name.clone(), schema: Some("shop".into()) };
    let (_, text) = verbatim(ddl_of(&mut m, of(&odd)).await);
    let (first, rest) = text.split_once('\n').unwrap();
    assert!(first.starts_with("-- sql_mode: ") && first.contains("NO_BACKSLASH_ESCAPES"), "{text}");
    assert!(rest.starts_with("DELIMITER ;;\n"), "{text}");
    let (_, text) = verbatim(ddl_of(&mut m, of(&plain)).await);
    assert!(text.starts_with("DELIMITER ;;\n"), "{text}");
}

/// `:ddl kind name` picks the object of that kind when the name names several; a kind it does not
/// name is not found. A name with a character MySQL never has in a name (above U+FFFF) names
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_kind_word_picks_one_object_of_a_shared_name() {
    use datarig_core::driver::ddl::{DdlObject, ObjectKind};
    let test = "a_kind_word_picks_one_object_of_a_shared_name";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "ddlkind", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let _proc = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{}", t.name) };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS {}", t.q())).await.unwrap();
    a.query_drop(format!("CREATE DEFINER = {DEFINER} PROCEDURE {}() SELECT 1", t.q())).await.unwrap();
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let named = |name: String| DdlObject::Named { name, schema: Some("shop".into()) };
    let n = &t.name;
    assert_eq!(
        ddl_of(&mut m, named(n.clone())).await,
        Err(DbError::Ambiguous(vec![ObjectKind::Table, ObjectKind::Procedure]))
    );
    let (name, text) = verbatim(ddl_of(&mut m, named(format!("procedure {n}"))).await);
    assert_eq!(name, format!("shop.{n}()"));
    assert!(text.contains(&format!(" PROCEDURE `{n}`()")), "{text}");
    let (_, text) = verbatim(ddl_of(&mut m, named(format!("TABLE shop.`{n}`"))).await);
    assert!(text.starts_with(&format!("CREATE TABLE `{n}` (")), "{text}");
    // A table and a view are one kind to a kind word: one statement reads both.
    let (_, as_view) = verbatim(ddl_of(&mut m, named(format!("view {n}"))).await);
    assert!(as_view.starts_with(&format!("CREATE TABLE `{n}` (")), "{as_view}");
    for kind in ["function", "trigger", "event"] {
        assert_eq!(ddl_of(&mut m, named(format!("{kind} {n}"))).await, Err(DbError::NotFound), "{kind}");
    }
    assert_eq!(ddl_of(&mut m, named("zz_it_\u{1F600}".into())).await, Err(DbError::NotFound));
}

/// A bare name on a session without a database says to name the database; a name of three parts
/// is not a name here.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_cannot_be_looked_up_says_why() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_name_that_cannot_be_looked_up_says_why";
    let Some(url) = my_url(test) else { return };
    let mut m = Conn::start(&in_database(&url, ""), SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let named = |name: &str| DdlObject::Named { name: name.into(), schema: None };
    assert_eq!(ddl_of(&mut m, named("orders")).await, Err(DbError::NoDatabase));
    assert!(verbatim(ddl_of(&mut m, named("shop.orders")).await).1.starts_with("CREATE TABLE `orders`"));
    assert_eq!(ddl_of(&mut m, named("a.b.c")).await, Err(DbError::NotAName));
}

/// A trigger's DDL is `SHOW CREATE TRIGGER`'s text, as it was written (`information_schema`
/// keeps the statement with its strings unescaped): a body with `''` and `\\` in its strings runs
/// again on a copy, reads back the same, and the copy writes the same value.
#[tokio::test(flavor = "multi_thread")]
async fn a_triggers_strings_run_again_as_written() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_triggers_strings_run_again_as_written";
    let Some((url, admin)) = urls(test) else { return };
    let ddl = ["CREATE TABLE {t} (id INT PRIMARY KEY, v VARCHAR(40))"];
    let (t, c) = (Table::make(&admin, "ddlesc", &ddl).await, Table::make(&admin, "ddlescc", &ddl).await);
    let (trigger, copy) = (format!("{}_bi", t.name), format!("{}_bi", c.name));
    let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
    let body = r"SET NEW.v = CONCAT('it''s', '\\', 'a\'b', NEW.v)";
    let my = mariadb(&url).await;
    let made =
        format!("CREATE TRIGGER {} BEFORE INSERT ON {} FOR EACH ROW {body}", typed(my, &trigger), typed(my, &t.name));
    q.ok(1, &made).await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let of =
        |table: &str, name: &str| DdlObject::Trigger { schema: "shop".into(), table: table.into(), name: name.into() };
    let (_, text) = verbatim(ddl_of(&mut m, of(&t.name, &trigger)).await);
    assert!(text.contains(body), "as written: {text}");
    let renamed = text
        .replace(&format!("`{trigger}`"), &format!("`{copy}`"))
        .replace(&format!("`{}`", t.name), &format!("`{}`", c.name));
    let mut id = 10;
    replay(&mut q, &mut id, &renamed).await;
    assert_eq!(verbatim(ddl_of(&mut m, of(&c.name, &copy)).await).1, renamed);
    for table in [&t.name, &c.name] {
        q.ok(20, &format!("INSERT INTO {table} (id, v) VALUES (1, '!')")).await;
    }
    let value = |evs: Vec<DbEvent>| page_of(&evs).1[0][0].clone();
    let a = value(q.run(21, &[&format!("SELECT v FROM {}", t.name)]).await);
    let b = value(q.run(22, &[&format!("SELECT v FROM {}", c.name)]).await);
    assert_eq!(a.as_deref(), Some(r"it's\a'b!"));
    assert_eq!(a, b);
}

/// The text of the DDL `object`, the database it runs in and the dialect it is written in.
async fn ddl_written(m: &mut Conn, object: datarig_core::driver::ddl::DdlObject) -> (String, Option<String>, Dialect) {
    match ddl_of(m, object).await {
        Ok(datarig_core::driver::ddl::DdlSource::Verbatim { text, database, written_in: Some(d), .. }) => {
            (text, database, d)
        }
        other => panic!("not the server's text with its dialect: {other:?}"),
    }
}

/// `text` with each `` `a` `` of `names` written `` `b` ``.
fn renamed(text: &str, names: &[(&str, String)]) -> String {
    names.iter().fold(text.to_string(), |t, (a, b)| t.replace(&format!("`{a}`"), &format!("`{b}`")))
}

/// Strings with a backslash and a quote, in a table's defaults and check, a view's query (in
/// another database), a function's body and a trigger's, all made in the server's default mode:
/// opened in a console of either mode (`o`: the strings written as that console reads them,
/// `sql::requote`) and run there, each makes the same object. A table's and a view's DDL read back
/// the same; the function returns, and the trigger writes, the same values.
#[tokio::test(flavor = "multi_thread")]
async fn a_ddl_opened_in_a_console_of_either_mode_makes_the_same_object() {
    use datarig_core::driver::ddl::DdlObject;
    use datarig_core::sql::requote::requote_strings;
    let test = "a_ddl_opened_in_a_console_of_either_mode_makes_the_same_object";
    let Some((url, admin)) = urls(test) else { return };
    // A check's name is the database's: named after the table. An expression (an expression
    // default, a check) with a quote in a string cannot be made under NO_BACKSLASH_ESCAPES at all
    // (the server prints it with backslash escapes and reads that back in the session's mode),
    // so those have a backslash only.
    let ddl = format!(
        r"CREATE TABLE {{t}} (id INT PRIMARY KEY, v VARCHAR(40) DEFAULT 'a\\b''c',
        w VARCHAR(20) DEFAULT ('x\\y'), CONSTRAINT zz_it_ddlq_{}_chk CHECK (v <> 'q\\r'))",
        std::process::id()
    );
    let t = Table::make(&admin, "ddlq", &[&ddl]).await;
    let n = t.name.clone();
    let (view, func, trig) = (format!("{n}_v"), format!("{n}_f"), format!("{n}_bi"));
    let modes = [("e", false), ("n", true)];
    let mut guards = vec![
        Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS datarig.{view}") },
        Cleanup { url: admin.clone(), sql: format!("DROP FUNCTION IF EXISTS shop.{func}") },
    ];
    for (c, _) in modes {
        for sql in [
            format!("DROP TABLE IF EXISTS shop.{n}{c}"),
            format!("DROP VIEW IF EXISTS datarig.{view}{c}"),
            format!("DROP FUNCTION IF EXISTS shop.{func}{c}"),
        ] {
            guards.push(Cleanup { url: admin.clone(), sql });
        }
    }
    let mut a = side(&admin).await;
    let my = is_mariadb(&mut a).await;
    for sql in [
        // The copies the consoles make below.
        format!("DROP TABLE IF EXISTS shop.{n}e, shop.{n}n"),
        format!("DROP FUNCTION IF EXISTS shop.{func}"),
        format!("DROP FUNCTION IF EXISTS shop.{func}e"),
        format!("DROP FUNCTION IF EXISTS shop.{func}n"),
        format!(r"CREATE VIEW datarig.{view} AS SELECT id, 'a\\b''c' AS x FROM shop.{n}"),
        format!(
            r"CREATE DEFINER = {DEFINER} FUNCTION shop.{func}() RETURNS VARCHAR(40) DETERMINISTIC
              RETURN CONCAT('a\\b', 'it''s')"
        ),
        format!(
            r"CREATE TRIGGER shop.{} BEFORE INSERT ON shop.{} FOR EACH ROW SET NEW.v = CONCAT('p\\q''r', NEW.v)",
            typed(my, &trig),
            typed(my, &n)
        ),
    ] {
        a.query_drop(sql).await.unwrap();
    }
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let rel = |schema: &str, name: &str| DdlObject::Relation { schema: schema.into(), name: name.into() };
    let table = ddl_written(&mut m, rel("shop", &n)).await;
    let view_ddl = ddl_written(&mut m, rel("datarig", &view)).await;
    let func_ddl =
        ddl_written(&mut m, DdlObject::Named { name: format!("function {func}"), schema: Some("shop".into()) }).await;
    let trig_ddl =
        ddl_written(&mut m, DdlObject::Trigger { schema: "shop".into(), table: n.clone(), name: trig.clone() }).await;
    let mut id = 0;
    for (c, nbe) in modes {
        let console = Dialect::MySql(MySqlMode { no_backslash_escapes: nbe, ..MySqlMode::default() });
        let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
        let mut qd = Conn::open(&in_database(&admin, "datarig"), SessionRole::Query, false, test).await;
        if nbe {
            for s in [&mut q, &mut qd] {
                s.ok(1, "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',NO_BACKSLASH_ESCAPES')").await;
            }
        }
        // As `o` opens each: in its own database, the strings as the console reads them.
        let open = |(text, database, from): &(String, Option<String>, Dialect)| {
            (requote_strings(text, *from, console).expect("requoted"), database.clone())
        };
        let (text, db) = open(&table);
        assert_eq!(db.as_deref(), Some("shop"));
        let table_names = [(n.as_str(), format!("{n}{c}")), (&format!("{n}_chk"), format!("{n}{c}_chk"))];
        replay(&mut q, &mut id, &renamed(&text, &table_names)).await;
        let (text, db) = open(&view_ddl);
        assert_eq!(db.as_deref(), Some("datarig"));
        replay(&mut qd, &mut id, &renamed(&text, &[(view.as_str(), format!("{view}{c}"))])).await;
        replay(&mut q, &mut id, &renamed(&open(&func_ddl).0, &[(func.as_str(), format!("{func}{c}"))])).await;
        let trig_names = [(n.as_str(), format!("{n}{c}")), (trig.as_str(), format!("{trig}{c}"))];
        replay(&mut q, &mut id, &renamed(&open(&trig_ddl).0, &trig_names)).await;
        // The table and the view read back as the originals do.
        let back = ddl_written(&mut m, rel("shop", &format!("{n}{c}"))).await.0;
        assert_eq!(
            renamed(&back, &[(&format!("{n}{c}"), n.clone()), (&format!("{n}{c}_chk"), format!("{n}_chk"))]),
            table.0,
            "{c}"
        );
        let back = ddl_written(&mut m, rel("datarig", &format!("{view}{c}"))).await.0;
        assert_eq!(renamed(&back, &[(&format!("{view}{c}"), view.clone())]), view_ddl.0, "{c}");
    }
    // The function returns, and the trigger and the defaults write, the same values.
    let mut q = Conn::open(&in_database(&admin, "shop"), SessionRole::Query, false, test).await;
    let one = |evs: Vec<DbEvent>| page_of(&evs).1[0].clone();
    let funcs = one(q.run(200, &[&format!("SELECT {func}(), {func}e(), {func}n()")]).await);
    assert_eq!(funcs, vec![Some(r"a\bit's".to_string()); 3]);
    let mut rows = Vec::new();
    for (i, table) in [n.clone(), format!("{n}e"), format!("{n}n")].iter().enumerate() {
        q.ok(210 + i as u64, &format!("INSERT INTO {table} (id) VALUES (1)")).await;
        rows.push(one(q.run(220 + i as u64, &[&format!("SELECT v, w FROM {table}")]).await));
    }
    assert_eq!(rows[0], vec![Some(r"p\q'ra\b'c".to_string()), Some(r"x\y".to_string())]);
    assert!(rows.iter().all(|r| *r == rows[0]), "{rows:?}");
    drop(guards);
}

/// An object of another database than the metadata session's: read with that database current,
/// so its text runs as written in a console there (where `o` opens it: the answer names it). The
/// session's other reads name their database and go on as before, and a name typed without one
/// is looked up in the database the request names, else the one the session opened in, never
/// the one it has current.
#[tokio::test(flavor = "multi_thread")]
async fn another_databases_ddl_runs_in_that_database() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "another_databases_ddl_runs_in_that_database";
    let Some((url, admin)) = urls(test) else { return };
    let n = format!("zz_it_ddlother_{}", std::process::id());
    let (view, tc, vc) = (format!("{n}_v"), format!("{n}c"), format!("{n}_vc"));
    let _guards = [
        format!("VIEW IF EXISTS datarig.{vc}"),
        format!("VIEW IF EXISTS datarig.{view}"),
        format!("TABLE IF EXISTS datarig.{tc}"),
        format!("TABLE IF EXISTS datarig.{n}"),
    ]
    .map(|w| Cleanup { url: admin.clone(), sql: format!("DROP {w}") });
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS datarig.{tc}, datarig.{n}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE datarig.{n} (id INT PRIMARY KEY, v VARCHAR(9) DEFAULT 'x')")).await.unwrap();
    a.query_drop(format!("CREATE VIEW datarig.{view} AS SELECT id, v FROM datarig.{n}")).await.unwrap();
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await;
    let rel = |name: &str| DdlObject::Relation { schema: "datarig".into(), name: name.into() };
    let (table, db, _) = ddl_written(&mut m, rel(&n)).await;
    assert_eq!(db.as_deref(), Some("datarig"));
    assert!(table.starts_with(&format!("CREATE TABLE `{n}` (")), "{table}");
    let (view_text, db, _) = ddl_written(&mut m, rel(&view)).await;
    assert_eq!(db.as_deref(), Some("datarig"));
    assert!(
        view_text.contains(&format!(" VIEW `{view}` AS select ")) && view_text.contains(&format!(" from `{n}`")),
        "{view_text}"
    );
    // Run in a console in that database, under other names: the same objects there.
    let mut q = Conn::open(&in_database(&admin, "datarig"), SessionRole::Query, false, test).await;
    let mut id = 0;
    let names = [(n.as_str(), tc.clone()), (view.as_str(), vc.clone())];
    replay(&mut q, &mut id, &renamed(&table, &names)).await;
    replay(&mut q, &mut id, &renamed(&view_text, &names)).await;
    assert_eq!(ddl_written(&mut m, rel(&tc)).await.0, renamed(&table, &names));
    assert_eq!(ddl_written(&mut m, rel(&vc)).await.0, renamed(&view_text, &names));
    // The session's other reads.
    m.session.send(DbCommand::LoadObjects { schema: "datarig".into() });
    match m.wait(|e| matches!(e, DbEvent::Objects { .. }), 15).await {
        DbEvent::Objects { result: Ok(o), .. } => {
            assert!(o.tables.contains(&n) && o.tables.contains(&tc), "{o:?}");
            assert!(o.views.contains(&view) && o.views.contains(&vc), "{o:?}");
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadObjects { schema: "shop".into() });
    match m.wait(|e| matches!(e, DbEvent::Objects { .. }), 15).await {
        DbEvent::Objects { result: Ok(o), .. } => {
            assert!(o.tables.contains(&"users".to_string()) && !o.tables.contains(&n), "{o:?}")
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadCatalog);
    match m.wait(|e| matches!(e, DbEvent::Catalog(_)), 15).await {
        DbEvent::Catalog(Ok(c)) => {
            assert!(c.relations.iter().any(|r| r.schema == "shop" && r.name == "users"));
            assert!(c.relations.iter().any(|r| r.schema == "datarig" && r.name == tc));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(structure_of(&mut m, "users").await.unwrap().columns[0].name, "id");
    // A typed name: in the database the request names, else the one the session opened in.
    let named =
        |name: &str, schema: Option<&str>| DdlObject::Named { name: name.into(), schema: schema.map(Into::into) };
    assert_eq!(ddl_written(&mut m, named(&n, Some("datarig"))).await.0, table);
    assert_eq!(ddl_of(&mut m, named(&n, None)).await, Err(DbError::NotFound), "not the current database's");
    assert!(ddl_written(&mut m, named("users", None)).await.0.starts_with("CREATE TABLE `users`"));
}

/// The key metadata `m` reads on `LoadKeys`.
async fn keys_of(m: &mut Conn) -> Result<datarig_core::driver::keys::KeyCatalog, DbError> {
    m.session.send(DbCommand::LoadKeys);
    match m.wait(|e| matches!(e, DbEvent::Keys(_)), 15).await {
        DbEvent::Keys(r) => r,
        _ => unreachable!(),
    }
}

/// The key metadata of every database: a primary key, a composite foreign key to another
/// database, unique keys (whole columns only: not a prefix, not an expression), generated
/// columns, `AUTO_INCREMENT`, views, and names compared as the server compares them.
#[tokio::test(flavor = "multi_thread")]
async fn the_metadata_session_reads_the_key_metadata() {
    use datarig_core::driver::keys::{Generated, KeyMarks, NameRule};
    let test = "the_metadata_session_reads_the_key_metadata";
    let Some((url, admin)) = urls(test) else { return };
    let pid = std::process::id();
    let parent = format!("zz_it_kparent_{pid}");
    let _parent = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS datarig.{parent}") };
    let mut a = side(&admin).await;
    // The table that references it first (`Table::make`'s name for `keys`).
    a.query_drop(format!("DROP TABLE IF EXISTS shop.zz_it_keys_{pid}, datarig.{parent}")).await.unwrap();
    let collation = referenced_collation(&mut a).await;
    a.query_drop(format!(
        "CREATE TABLE datarig.{parent} (a INT NOT NULL, b VARCHAR(10){collation} NOT NULL, PRIMARY KEY (a, b))"
    ))
    .await
    .unwrap();
    // MariaDB has no key on an expression.
    let on_expression = if is_mariadb(&mut a).await { "" } else { " UNIQUE KEY uq_fn ((qty + 1))," };
    a.disconnect().await.unwrap();
    let t = Table::make(
        &admin,
        "keys",
        &[&format!(
            "CREATE TABLE {{t}} (id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY, pa INT, pb VARCHAR(10),
               Code VARCHAR(20), note TEXT, qty INT, twice INT GENERATED ALWAYS AS (qty * 2) STORED,
               low VARCHAR(20) GENERATED ALWAYS AS (lower(Code)) VIRTUAL,
               UNIQUE KEY uq_code (Code), UNIQUE KEY uq_note (note(10)),{on_expression}
               CONSTRAINT zz_it_kfk_{pid} FOREIGN KEY (pa, pb) REFERENCES datarig.{parent} (a, b))"
        )],
    )
    .await;
    let view = Table::make(&admin, "kview", &[]).await;
    let _view = Cleanup { url: admin.clone(), sql: format!("DROP VIEW IF EXISTS {}", view.q()) };
    let mut a = side(&admin).await;
    a.query_drop(format!("CREATE VIEW {} AS SELECT id, Code FROM {}", view.q(), t.q())).await.unwrap();
    a.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let k = keys_of(&mut m).await.unwrap();
    let marks = |c: &str| k.marks_by_name("shop", &t.name, c);
    let (pk, fk, uq, none) = (
        KeyMarks { pk: true, ..KeyMarks::default() },
        KeyMarks { fk: true, ..KeyMarks::default() },
        KeyMarks { unique: true, ..KeyMarks::default() },
        KeyMarks::default(),
    );
    assert_eq!([marks("id"), marks("pa"), marks("pb"), marks("Code")], [pk, fk, fk, uq]);
    assert_eq!([marks("note"), marks("qty")], [none, none], "a prefix or an expression proves no column unique");
    let table = k.find(Some("shop"), &t.name).unwrap();
    let generated: Vec<(&str, Generated)> = table.columns.values().map(|c| (c.name.as_str(), c.generated)).collect();
    assert_eq!(generated[0], ("id", Generated::AutoIncrement), "AUTO_INCREMENT takes a value, 0 the next number");
    assert!(
        generated.contains(&("twice", Generated::Expression)) && generated.contains(&("low", Generated::Expression))
    );
    assert!(!table.view);
    assert!(k.find(Some("shop"), &view.name).unwrap().view);
    assert!(k.marks_by_name("datarig", &parent, "a").pk);
    // As the server compares names: a column's in any case.
    assert!(k.marks_by_name("shop", &t.name, "CODE").unique);
    let mut probe = side(&admin).await;
    let lctn: u8 = probe.query_first("SELECT @@lower_case_table_names").await.unwrap().unwrap();
    probe.disconnect().await.unwrap();
    assert_eq!(k.names(), NameRule::MySql { tables_ignore_case: lctn != 0 });
    if lctn == 0 {
        assert!(k.find(Some("shop"), &t.name.to_uppercase()).is_err(), "a table's case matters");
    } else {
        assert!(k.find(Some("SHOP"), &t.name.to_uppercase()).is_ok(), "lower_case_table_names = {lctn}");
    }
}

/// Two databases of the test's own (`zz_it_<what>_<pid>_<n>`), the first referencing the second
/// (dropped first), made by `admin` and dropped with the guards, also when the test fails.
async fn linked_databases(admin: &str, what: &str) -> (String, String, [Cleanup; 2]) {
    let (a, b) = (run_database(what), run_database(what));
    // Dropped in this order: a database whose table another database's key references cannot go
    // first.
    let guards = [
        Cleanup { url: admin.to_string(), sql: format!("DROP DATABASE IF EXISTS {a}") },
        Cleanup { url: admin.to_string(), sql: format!("DROP DATABASE IF EXISTS {b}") },
    ];
    let mut c = side(admin).await;
    for db in [&a, &b] {
        c.query_drop(format!("CREATE DATABASE {db}")).await.unwrap();
    }
    c.disconnect().await.unwrap();
    (a, b, guards)
}

/// The key metadata `url`'s account reads at connect.
async fn keys_at_connect(url: &str, test: &str) -> datarig_core::driver::keys::KeyCatalog {
    let mut m = Conn::start(url, SessionRole::Meta, false, test);
    let DbEvent::Keys(k) = m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await else { unreachable!() };
    k.expect("the keys")
}

/// The links between tables, as the key metadata reads them at connect: each foreign key with its
/// name, its columns in the key's order (not the table's), the database, table and columns it
/// references by name, checked by the server; and the relations graph built from them: a
/// composite link, a self-reference, a link to a unique key that is not the primary key, a link to
/// another database, a nullable link (`0..1`) and a link on the child's primary key (1:1), a
/// link to a table that is not there (made with `foreign_key_checks = 0`) as a stub, and no link
/// for a table whose engine drops `REFERENCES` (MyISAM; on MariaDB Aria too).
#[tokio::test(flavor = "multi_thread")]
async fn the_key_metadata_reads_the_links_between_tables() {
    use datarig_core::driver::keys::{KeySets, Link, LinkState, LinkTarget, Links, TypesAlike};
    use datarig_core::relations::{Card, Node, Stub, build};
    let test = "the_key_metadata_reads_the_links_between_tables";
    let Some((url, admin)) = urls(test) else { return };
    let (a, b, _dbs) = linked_databases(&admin, "links").await;
    let account = Account::make(&admin, "links", "BY 'pw'").await.unwrap();
    let mut c = side(&admin).await;
    let flat = if is_mariadb(&mut c).await { vec!["MyISAM", "Aria"] } else { vec!["MyISAM"] };
    for sql in [
        format!(
            "CREATE TABLE {b}.parent (a INT NOT NULL, b INT NOT NULL, code VARCHAR(10) NOT NULL, \
             PRIMARY KEY (a, b), UNIQUE KEY uq_code (code))"
        ),
        format!(
            "CREATE TABLE {a}.child (id INT PRIMARY KEY, pb INT NOT NULL, pa INT NOT NULL, code VARCHAR(10), up INT, \
             CONSTRAINT fk_pair FOREIGN KEY (pa, pb) REFERENCES {b}.parent (a, b), \
             CONSTRAINT fk_code FOREIGN KEY (code) REFERENCES {b}.parent (code), \
             CONSTRAINT fk_up FOREIGN KEY (up) REFERENCES {a}.child (id))"
        ),
        format!(
            "CREATE TABLE {a}.profile (child_id INT NOT NULL PRIMARY KEY, \
             CONSTRAINT fk_profile FOREIGN KEY (child_id) REFERENCES {a}.child (id))"
        ),
        // On this connection only, for the next statement.
        "SET SESSION foreign_key_checks = 0".to_string(),
        format!(
            "CREATE TABLE {a}.orphan (id INT PRIMARY KEY, gone_id INT, \
             CONSTRAINT fk_gone FOREIGN KEY (gone_id) REFERENCES {a}.gone (id))"
        ),
        "SET SESSION foreign_key_checks = 1".to_string(),
        format!("GRANT SELECT ON {a}.* TO '{}'@'%'", account.name),
        format!("GRANT SELECT ON {b}.* TO '{}'@'%'", account.name),
    ]
    .into_iter()
    .chain(flat.iter().map(|engine| {
        format!(
            "CREATE TABLE {a}.flat_{engine} (id INT PRIMARY KEY, child_id INT, \
             FOREIGN KEY (child_id) REFERENCES {a}.child (id)) ENGINE = {engine}"
        )
    })) {
        c.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c.disconnect().await.unwrap();
    let k = keys_at_connect(&as_user(&url, &account.name, "pw"), test).await;
    let id = |db: &str, table: &str| k.table_id(db, table).unwrap_or_else(|| panic!("{db}.{table}"));
    let Links::Read(links) = k.links() else { panic!("the links were read") };
    let mine: Vec<&Link> =
        links.iter().filter(|l| k.table(l.table).is_some_and(|t| t.schema == a || t.schema == b)).collect();
    let named = |db: &str, table: &str, columns: &[&str]| LinkTarget::Named {
        schema: db.into(),
        table: table.into(),
        columns: columns.iter().map(|c| c.to_string()).collect(),
    };
    let link = |name: &str, table: u32, columns: Vec<i16>, target: LinkTarget| Link {
        name: Some(name.into()),
        table,
        columns,
        target,
        state: LinkState::CheckedOnWrite,
        types: TypesAlike::BOTH,
    };
    let child = id(&a, "child");
    // `pa` is the child's third column and the key's first.
    let want = [
        link("fk_code", child, vec![4], named(&b, "parent", &["code"])),
        link("fk_pair", child, vec![3, 2], named(&b, "parent", &["a", "b"])),
        link("fk_up", child, vec![5], named(&a, "child", &["id"])),
        // Of a table that is not there no type is known.
        Link { types: TypesAlike::NEITHER, ..link("fk_gone", id(&a, "orphan"), vec![2], named(&a, "gone", &["id"])) },
        link("fk_profile", id(&a, "profile"), vec![1], named(&a, "child", &["id"])),
    ];
    assert_eq!(mine.len(), want.len(), "{mine:#?}");
    for w in &want {
        assert!(mine.contains(&w), "{w:?} in {mine:#?}");
    }
    let parent = id(&b, "parent");
    assert_eq!(k.table(parent).unwrap().key_sets, Some(KeySets { primary: Some(vec![1, 2]), unique: vec![vec![3]] }));
    let nulls: Vec<Option<bool>> = k.table(child).unwrap().columns.values().map(|c| c.not_null).collect();
    assert_eq!(nulls, [Some(true), Some(true), Some(true), Some(false), Some(false)]);
    for engine in &flat {
        let t = id(&a, &format!("flat_{engine}"));
        assert!(!links.iter().any(|l| l.table == t), "{engine} drops REFERENCES");
        assert!(!k.marks_by_name(&a, &format!("flat_{engine}"), "child_id").fk, "{engine}");
    }
    let g = build(&k).expect("a graph");
    let edge = |name: &str| {
        let i = links.iter().position(|l| l.name.as_deref() == Some(name) && mine.contains(&l)).unwrap();
        g.edges().iter().find(|e| e.link == i).unwrap_or_else(|| panic!("{name}"))
    };
    let cards = |name: &str| {
        let m = edge(name).multiplicity;
        (m.parent, m.child)
    };
    let pair = edge("fk_pair");
    assert_eq!((pair.to, pair.target_columns.clone()), (Node::Table(parent), Some(vec![1, 2])));
    assert_eq!(cards("fk_pair"), (Card::One, Card::Many), "NOT NULL columns, no key of the child");
    assert_eq!(edge("fk_code").target_columns, Some(vec![3]), "the unique key that is not the primary key");
    assert_eq!(cards("fk_code"), (Card::ZeroOrOne, Card::Many), "a nullable link");
    assert_eq!(cards("fk_profile"), (Card::One, Card::ZeroOrOne), "one to one");
    assert_eq!((edge("fk_up").from, edge("fk_up").to), (Node::Table(child), Node::Table(child)), "a self-reference");
    let Node::Stub(s) = edge("fk_gone").to else { panic!("a stub") };
    assert_eq!(g.stub(s), Some(&Stub::MissingOrUnseen { schema: a.clone(), table: "gone".into() }));
    let n = g.neighbourhood(child);
    assert_eq!(n.neighbours, [Node::Table(parent), Node::Table(id(&a, "profile"))]);
}

/// `information_schema` shows only what the account may see: a link to a table it cannot see
/// still names that table (a stub), and the tables it cannot see have no links.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_to_a_table_the_account_cannot_see_is_a_stub() {
    use datarig_core::driver::keys::Links;
    use datarig_core::relations::{Node, Stub, build};
    let test = "a_link_to_a_table_the_account_cannot_see_is_a_stub";
    let Some((url, admin)) = urls(test) else { return };
    let (a, b, _dbs) = linked_databases(&admin, "linkseen").await;
    let account = Account::make(&admin, "linkseen", "BY 'pw'").await.unwrap();
    let mut c = side(&admin).await;
    for sql in [
        format!("CREATE TABLE {b}.parent (id INT PRIMARY KEY)"),
        format!(
            "CREATE TABLE {b}.other (id INT PRIMARY KEY, parent_id INT, FOREIGN KEY (parent_id) REFERENCES {b}.parent (id))"
        ),
        format!(
            "CREATE TABLE {a}.child (id INT PRIMARY KEY, parent_id INT NOT NULL, \
             CONSTRAINT fk_hidden FOREIGN KEY (parent_id) REFERENCES {b}.parent (id))"
        ),
        format!("GRANT SELECT ON {a}.* TO '{}'@'%'", account.name),
    ] {
        c.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c.disconnect().await.unwrap();
    let k = keys_at_connect(&as_user(&url, &account.name, "pw"), test).await;
    assert!(k.find(Some(&b), "parent").is_err(), "not seen");
    let child = k.table_id(&a, "child").expect("seen");
    let Links::Read(links) = k.links() else { panic!("the links were read") };
    assert!(links.iter().all(|l| k.table(l.table).is_some_and(|t| t.schema != b)), "no link of a table not seen");
    let i = links.iter().position(|l| l.table == child).expect("the child's link");
    assert_eq!(links[i].name.as_deref(), Some("fk_hidden"));
    let g = build(&k).unwrap();
    let e = g.edges().iter().find(|e| e.link == i).unwrap();
    let Node::Stub(s) = e.to else { panic!("a stub: {e:?}") };
    assert_eq!(g.stub(s), Some(&Stub::MissingOrUnseen { schema: b.clone(), table: "parent".into() }));
    assert!(e.multiplicity.unknown.parent_keys, "the parent's keys are not known");
}

/// A link on the child's unique text key is one to one when both columns compare by the same
/// collation. Neither server makes such a key between columns of two collations, but MySQL lets
/// `foreign_key_checks = 0` change a column's collation afterwards: the link is then one to many,
/// as values that differ may compare equal. MariaDB refuses that change.
#[tokio::test(flavor = "multi_thread")]
async fn links_on_text_keys_compare_by_collation() {
    use datarig_core::relations::{Card, build};
    let test = "links_on_text_keys_compare_by_collation";
    let Some((url, admin)) = urls(test) else { return };
    let db = run_database("linkcoll");
    let _db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    let account = Account::make(&admin, "linkcoll", "BY 'pw'").await.unwrap();
    let text = "VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin";
    let mut c = side(&admin).await;
    for sql in [
        format!("CREATE DATABASE {db}"),
        format!("CREATE TABLE {db}.codes (code {text} NOT NULL PRIMARY KEY)"),
        format!(
            "CREATE TABLE {db}.same (id INT PRIMARY KEY, code {text} UNIQUE, \
             CONSTRAINT fk_same FOREIGN KEY (code) REFERENCES {db}.codes (code))"
        ),
        format!(
            "CREATE TABLE {db}.other (id INT PRIMARY KEY, code {text} UNIQUE, \
             CONSTRAINT fk_other FOREIGN KEY (code) REFERENCES {db}.codes (code))"
        ),
        format!("GRANT SELECT ON {db}.* TO '{}'@'%'", account.name),
    ] {
        c.query_drop(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // On this connection only, around the change.
    c.query_drop("SET SESSION foreign_key_checks = 0").await.unwrap();
    let changed = c
        .query_drop(format!(
            "ALTER TABLE {db}.other MODIFY code VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci"
        ))
        .await;
    c.query_drop("SET SESSION foreign_key_checks = 1").await.unwrap();
    let mariadb = is_mariadb(&mut c).await;
    c.disconnect().await.unwrap();
    match (&changed, mariadb) {
        (Ok(()), _) => {}
        (Err(_), true) => not_on_mariadb(test, "a column of a foreign key keeps its collation, the change is refused"),
        (Err(e), false) => panic!("the collation change: {e}"),
    }
    let k = keys_at_connect(&as_user(&url, &account.name, "pw"), test).await;
    let g = build(&k).expect("a graph");
    let child = |table: &str| {
        let id = k.table_id(&db, table).unwrap();
        let e = g.edges().iter().find(|e| e.from == datarig_core::relations::Node::Table(id)).unwrap();
        (e.multiplicity.child, e.multiplicity.unknown.comparison)
    };
    assert_eq!(child("same"), (Card::ZeroOrOne, false), "one to one");
    if changed.is_ok() {
        assert_eq!(child("other"), (Card::Many, false), "the columns compare by two collations");
    }
}

/// Reading the key metadata never queues behind another session's metadata lock (held by
/// `LOCK TABLES … WRITE`, or asked for by an `ALTER TABLE` that waits behind a held result) nor
/// waits for any lock, and answers with the keys; no other session waits for a lock of its, and it
/// keeps none (as the server shows them, [`watched`]).
#[tokio::test(flavor = "multi_thread")]
async fn the_keys_read_never_queues_behind_a_metadata_lock_nor_keeps_one() {
    let test = "the_keys_read_never_queues_behind_a_metadata_lock_nor_keeps_one";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "keyslock", 200_000).await;
    let mut wide = side(&admin).await;
    wide.query_drop(format!("ALTER TABLE {} MODIFY v VARCHAR(200)", t.q())).await.unwrap();
    wide.query_drop(format!("UPDATE {} SET v = REPEAT('x', 200)", t.q())).await.unwrap();
    wide.disconnect().await.unwrap();
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let mut side_admin = side(&admin).await;
    let meta = only_session(&mut side_admin, SessionRole::Meta, test).await;
    let read = |k: Result<datarig_core::driver::keys::KeyCatalog, DbError>, name: &str| {
        let k = k.expect("the keys, never Locked");
        assert!(k.marks_by_name("shop", name, "id").pk);
    };
    // A guard, as for the structure: a new table out of the server's cache, and the read opens
    // nothing.
    let fresh = numbers(&admin, "keysopen", 10).await;
    side_admin.query_drop(format!("FLUSH TABLES {}", fresh.q())).await.unwrap();
    // MariaDB has no data dictionary: a read of every table's columns opens their definitions.
    let opens_none = !is_mariadb(&mut side_admin).await;
    if !opens_none {
        not_on_mariadb(
            test,
            "a read of the whole server's keys opens the tables' definitions, there is no data dictionary",
        );
    }
    read(keys_of(&mut m).await, &t.name);
    assert!(!opens_none || !is_open(&mut side_admin, "shop", &fresh.name).await, "flushed");
    read(keys_of(&mut m).await, &fresh.name);
    assert!(!opens_none || !is_open(&mut side_admin, "shop", &fresh.name).await, "no table was opened");
    // 1. Another session holds `LOCK TABLES … WRITE`, and writes while the read runs.
    let mut lock = side(&admin).await;
    lock.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let locker = u64::from(lock.id());
    let (k, seen) = watched(&admin, meta, &[locker], &t.name, async {
        m.session.send(DbCommand::LoadKeys);
        lock.query_drop(format!("INSERT INTO {} VALUES (999999, 'w')", t.q())).await.unwrap();
        match m.wait(|e| matches!(e, DbEvent::Keys(_)), 10).await {
            DbEvent::Keys(k) => k,
            _ => unreachable!(),
        }
    })
    .await;
    assert!(seen.held_up.is_empty(), "the locking session waited for the read: {:?}", seen.held_up);
    assert!(seen.queued.is_empty(), "the read waited for a lock: {:?}", seen.queued);
    read(k, &t.name);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    lock.query_drop("UNLOCK TABLES").await.unwrap();
    // 2. A held result keeps a shared lock and an `ALTER TABLE` waits for it.
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = q.run_as(1, &[&format!("SELECT * FROM {}", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    let (alter_id, alter) = waiting_alter(&admin, &t.q()).await;
    let (k, seen) = watched(&admin, meta, &[alter_id], &t.name, keys_of(&mut m)).await;
    assert!(seen.held_up.is_empty(), "the ALTER waited for the read: {:?}", seen.held_up);
    assert!(seen.queued.is_empty(), "the read queued behind the ALTER: {:?}", seen.queued);
    read(k, &t.name);
    assert_eq!(metadata_locks_of(&mut side_admin, meta).await, 0, "no lock kept");
    assert!(alter_waits(&mut side_admin, alter_id).await, "the ALTER still waits for the held result");
    q.session.send(DbCommand::ClosePortal { id: 1 });
    q.ok(2, "SELECT 1").await;
    assert!(alter.await.unwrap().is_ok());
    side_admin.disconnect().await.unwrap();
}

/// Every column of `table` as one hash per row, by `id`: its values' bytes (a NULL apart).
async fn row_hashes(c: &mut mysql_async::Conn, table: &str, columns: &[&str]) -> Vec<(i64, String)> {
    let parts: Vec<String> = columns.iter().map(|c| format!("IFNULL(HEX(`{c}`), 'NULL')")).collect();
    let sql = format!("SELECT id, SHA2(CONCAT_WS('|', {}), 256) FROM {table} ORDER BY id", parts.join(", "));
    c.query(sql).await.unwrap()
}

/// The last [`SessionValues`](datarig_core::driver::SessionValues) and sql mode `evs` report.
fn reported(evs: &[DbEvent]) -> (Option<datarig_core::driver::SessionValues>, Option<MySqlMode>) {
    let values = evs.iter().rev().find_map(|e| match e {
        DbEvent::SessionValues(v) => Some(v.clone()),
        _ => None,
    });
    let mode = evs.iter().rev().find_map(|e| match e {
        DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => Some(*m),
        _ => None,
    });
    (values, mode)
}

/// The rows of `SELECT <select> FROM table` on query session `q`, copied as SQL by the app's own
/// path ([`export::sql_cells`], then [`insert_source`] and the writer for an INSERT, `update` true
/// [`update_source`] for an UPDATE), in the session's mode `mode` and values `values`, the values
/// written into the SQL as a server that reads offsets as `offsets` says reads them; or the
/// column the copy refuses.
#[allow(clippy::too_many_arguments)]
async fn copied_as_sql(
    q: &mut Conn,
    id: u64,
    keys: &datarig_core::driver::keys::KeyCatalog,
    table: &Table,
    select: &str,
    mode: MySqlMode,
    values: &datarig_core::driver::SessionValues,
    offsets: &datarig_core::engine::Support,
    update: bool,
) -> Result<String, datarig_core::export::Refused> {
    use datarig_core::driver::keys::{Generated, insert_source, update_source};
    use datarig_core::export::{self, Format, Kind, SqlColumn, Target, UpdateTarget, Writer};
    let sql = format!("SELECT {select} FROM `shop`.`{}`", table.name);
    let evs = q.run(id, &[&sql]).await;
    let (cols, rows, more) = page_of(&evs);
    assert!(!more);
    let d = Dialect::MySql(mode);
    let origins: Vec<_> = cols.iter().map(|c| c.origin.clone()).collect();
    let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    let columns: Vec<export::Column> =
        cols.iter().map(|c| export::Column { name: &c.name, kind: Kind::of_column(c) }).collect();
    let sql_columns: Vec<SqlColumn> = cols
        .iter()
        .map(|c| SqlColumn {
            name: &c.name,
            type_name: &c.type_name,
            kind: c.kind,
            auto_increment: !update
                && c.origin
                    .as_ref()
                    .and_then(|o| keys.column(o))
                    .is_some_and(|k| k.generated == Generated::AutoIncrement),
            ascii_whole_only: c.ascii_whole_only,
            undecodable: c.undecodable,
            may_be_cut: c.may_be_cut,
        })
        .collect();
    let read_in = datarig_core::driver::ReadIn::Values(values.clone());
    let cells = export::sql_cells(d, &sql_columns, &read_in, keys.server_zone())?;
    // The columns whose values go into the SQL text: judged as the server reads them.
    let (update_plan, insert_plan) = match update {
        true => {
            (Some(update_source(d, Some(keys), &origins, &names, &sql).expect("rows of one table with its key")), None)
        }
        false => (None, Some(insert_source(d, Some(keys), &origins, &names, &sql).expect("rows of one table"))),
    };
    let written: Vec<usize> = match (&update_plan, &insert_plan) {
        (Some(p), _) => p.set.iter().chain(&p.keys).map(|c| c.0).collect(),
        (_, Some(p)) => p.columns.iter().map(|c| c.0).collect(),
        (None, None) => Vec::new(),
    };
    let owned: Vec<Vec<Option<String>>> = rows
        .iter()
        .map(|r| {
            r.iter()
                .enumerate()
                .map(|(i, v)| {
                    let taken = |v| match written.contains(&i) {
                        true => cells.literal(i, v, offsets),
                        false => cells.cell(i, v),
                    };
                    v.as_deref().map(|v| taken(v).map(|c| c.into_owned())).transpose()
                })
                .collect::<Result<_, _>>()
        })
        .collect::<Result<_, _>>()?;
    let rows: Vec<export::Row> = owned.iter().map(|r| r.iter().map(|v| v.as_deref()).collect()).collect();
    if let Some(plan) = update_plan {
        let target =
            UpdateTarget { schema: &plan.table.schema, name: &plan.table.name, set: plan.set.clone(), keys: plan.keys };
        let mut w = Writer::new(Format::Update(d, target), &columns);
        w.rows(&rows);
        return Ok(w.finish());
    }
    let plan = insert_plan.expect("an INSERT");
    let target = Target::Table {
        schema: &plan.table.schema,
        name: &plan.table.name,
        columns: plan.columns.iter().map(|c| c.1).collect(),
        overriding: plan.overriding,
    };
    let written: Vec<export::Column> = plan.columns.iter().map(|c| columns[c.0]).collect();
    let rows: Vec<export::Row> = rows.iter().map(|r| plan.columns.iter().map(|c| r[c.0]).collect()).collect();
    let mut w = Writer::new(Format::Sql(d, target), &written);
    w.rows(&rows);
    Ok(w.finish())
}

/// Run every statement of `text` (split as the editor splits what it runs, in dialect `d`) on
/// `q`, each succeeding.
async fn run_all(q: &mut Conn, first_id: u64, text: &str, d: Dialect) {
    let statements: Vec<String> =
        datarig_core::sql::split::split_in(text, d).iter().map(|st| st.body(text).to_string()).collect();
    assert!(!statements.is_empty(), "{text}");
    for (i, statement) in statements.iter().enumerate() {
        let evs = q.run(first_id + i as u64, &[statement.as_str()]).await;
        assert!(!matches!(evs.last(), Some(DbEvent::Failed { .. })), "{statement}: {evs:?}");
    }
}

/// Rows of every kind of value copied as SQL `INSERT` and `UPDATE` statements by the app's own
/// path, run back into a copy of the table, are the rows byte for byte: in the server's default
/// escaping, `NO_BACKSLASH_ESCAPES` and `ANSI_QUOTES`, and run in a session in another mode and
/// another time zone than the one they were copied in (a string with a backslash is written as
/// its bytes, a `TIMESTAMP` with its offset where the server reads one: on MariaDB its copy is
/// refused, and the rows without it run back). What would not be written whole is refused: a
/// `FLOAT`, text read in latin1, a `TIMESTAMP` in a zone with daylight saving (where one shown
/// time is two instants).
#[tokio::test(flavor = "multi_thread")]
async fn rows_copied_as_sql_run_back_byte_for_byte() {
    use datarig_core::export::NotWhole;
    let test = "rows_copied_as_sql_run_back_byte_for_byte";
    let Some((url, admin)) = urls(test) else { return };
    let columns = [
        "id", "txt", "js", "bin", "blb", "bt", "d", "dt", "ts", "tm", "yr", "big", "amount", "nul", "dbl", "en", "st",
        "geo", "bn", "lat", "twice",
    ];
    let create = "CREATE TABLE {t} (id INT PRIMARY KEY, txt VARCHAR(100), js JSON, bin VARBINARY(20), blb BLOB, \
                  bt BIT(10), d DATE, dt DATETIME(6), ts TIMESTAMP(3) NULL, tm TIME(2), yr YEAR, \
                  big BIGINT UNSIGNED, amount DECIMAL(30,10), nul VARCHAR(5), dbl DOUBLE, \
                  en ENUM('a', 'b c', 'it''s'), st SET('x', 'y', 'z'), geo GEOMETRY NULL, bn BINARY(4), \
                  lat VARCHAR(20) CHARACTER SET latin1, twice INT GENERATED ALWAYS AS (id * 2) STORED)";
    // Zero dates are kept: the modes leave out NO_ZERO_DATE and NO_ZERO_IN_DATE. The rows are
    // written in UTC: rows 1 and 4 are the two instants Europe/Berlin shows as 02:30 on the
    // night its clocks go back.
    let base = "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION";
    let setup = [format!("SET SESSION sql_mode = '{base}'"), "SET SESSION time_zone = '+00:00'".to_string()];
    let fill = "INSERT INTO {t} (id, txt, js, bin, blb, bt, d, dt, ts, tm, yr, big, amount, nul, dbl, en, st, geo, bn, lat) \
        VALUES \
        (1, 'back\\\\slash \\'q\\' \"dq\" tab\\tnl\\n', '{\"a\": \"b\\\\\\\\c\", \"q\": \"\\\\\"x\\\\\"\"}', \
         0x00FF275C22, 0x00, b'1010101010', '2024-02-29', '2024-02-29 23:59:59.123456', \
         '2024-10-27 00:30:00.500', '-838:59:59.00', 2024, 18446744073709551615, \
         -12345678901234567890.0123456789, NULL, 1.2345678901234567, 'it''s', 'x,z', \
         ST_GeomFromText('POINT(1 2)'), 0x0102, CONCAT('caf', _latin1 X'E9')), \
        (2, CONCAT('nul', CHAR(0), 'byte ', _utf8mb4 X'F09F9880', ' emoji'), '[1, \"\\\\u00e9\", null]', \
         '', NULL, b'0', '0000-00-00', '0000-00-00 00:00:00', '0000-00-00 00:00:00', '00:00:00', 0000, 0, 0, '', \
         -0.0, 'b c', '', NULL, 0x00000000, _latin1 X'E9'), \
        (3, '', 'null', NULL, 0x0A0D1A, b'1111111111', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'x', \
         1e308, NULL, NULL, NULL, NULL, NULL), \
        (4, 'second', '{}', NULL, NULL, NULL, NULL, NULL, '2024-10-27 01:30:00', NULL, NULL, NULL, NULL, NULL, \
         NULL, NULL, NULL, NULL, NULL, NULL)";
    for (n, flag) in ["", ",NO_BACKSLASH_ESCAPES", ",ANSI_QUOTES"].iter().enumerate() {
        let mode = format!("{base}{flag}");
        let ddl = |sql: &str| vec![setup[0].clone(), setup[1].clone(), sql.to_string()];
        let src = Table::make(
            &admin,
            &format!("golden{n}"),
            &ddl(create).iter().chain([&fill.to_string()]).map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        let copy = Table::make(
            &admin,
            &format!("golden{n}_copy"),
            &ddl(create).iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        // The table is read from the session's catalog: the keys read after it was made.
        let mut m = Conn::start(&url, SessionRole::Meta, false, test);
        m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
        let keys = keys_of(&mut m).await.unwrap();
        // The session says its mode as it starts, which a statement that leaves it as it is
        // does not say again.
        let mut q = Conn::start(&url, SessionRole::Query, false, test);
        let DbEvent::Server(facts) = q.wait(|e| matches!(e, DbEvent::Server(_)), 15).await else {
            panic!("what the server is")
        };
        let offsets = facts.engine().spec().values.zoned_literal(&facts);
        assert_eq!(offsets, offsets_expected(&facts), "{facts:?}");
        let offsets_read = offsets == datarig_core::engine::Fact::Known(());
        // The columns copied and compared: on a server that reads no offset, all but the TIMESTAMP.
        let compared: Vec<&str> = columns.iter().copied().filter(|c| offsets_read || *c != "ts").collect();
        let select = if offsets_read { "*".to_string() } else { compared.join(", ") };
        let DbEvent::Language(Language::Sql(Dialect::MySql(started) | Dialect::MariaDb(started))) =
            q.wait(|e| matches!(e, DbEvent::Language(_)), 15).await
        else {
            panic!("a MySQL language")
        };
        q.wait(|e| matches!(e, DbEvent::Connected), 15).await;
        let evs = q.run(1, &[&format!("SET SESSION sql_mode = '{mode}'")]).await;
        let evs2 = q.run(2, &["SET SESSION time_zone = '+00:00'"]).await;
        let (_, session_mode) = reported(&evs);
        let (values, _) = reported(&evs2);
        let (session_mode, values) = (session_mode.unwrap_or(started), values.expect("the new zone"));
        assert_eq!(values.time_zone, "+00:00");
        assert_eq!(
            (session_mode.no_backslash_escapes, session_mode.ansi_quotes),
            (flag.contains("BACKSLASH"), flag.contains("ANSI")),
            "{mode}"
        );
        // Where the server reads no offset, the TIMESTAMP's copy is refused.
        let every = copied_as_sql(&mut q, 3, &keys, &src, "*", session_mode, &values, &offsets, false).await;
        match &offsets {
            datarig_core::engine::Fact::Known(()) => assert!(every.is_ok(), "{every:?}"),
            datarig_core::engine::Fact::No(why) | datarig_core::engine::Fact::Unknown(why) => {
                let refused = every.unwrap_err();
                assert_eq!((refused.column.as_str(), refused.why), ("ts", NotWhole::NoOffsetLiteral(why.clone())));
            }
        }
        let insert =
            copied_as_sql(&mut q, 4, &keys, &src, &select, session_mode, &values, &offsets, false).await.unwrap();
        let insert = insert.replace(&format!("`{}`", src.name), &format!("`{}`", copy.name));
        assert!(!insert.contains("OVERRIDING") && !insert.contains("`twice`"), "{insert}");
        assert_eq!(insert.contains("'2024-10-27 00:30:00.500+00:00'"), offsets_read, "{insert}");
        // Run back in another mode and another zone than the copy was made in.
        let other = if flag.is_empty() { format!("{base},NO_BACKSLASH_ESCAPES") } else { base.to_string() };
        q.ok(10, &format!("SET SESSION sql_mode = '{other}'")).await;
        q.ok(11, "SET SESSION time_zone = '+05:00'").await;
        let other_mode = MySqlMode { no_backslash_escapes: other.contains("BACKSLASH"), ..session_mode };
        run_all(&mut q, 20, &insert, Dialect::MySql(MySqlMode { ansi_quotes: false, ..other_mode })).await;
        let mut a = side(&admin).await;
        let want = row_hashes(&mut a, &src.q(), &compared).await;
        assert_eq!(row_hashes(&mut a, &copy.q(), &compared).await, want, "INSERT, {mode}:\n{insert}");
        // UPDATE: the copy's rows changed, then set back by the statements.
        a.query_drop(format!(
            "UPDATE {} SET txt = 'changed', js = '{{}}', bin = NULL, blb = 0x01, bt = b'0', d = NULL, \
             dt = '2000-01-01', ts = '2000-01-01 00:00:00', tm = '01:00:00', yr = 1999, big = 1, amount = 2, \
             nul = 'y', dbl = 3, en = 'a', st = 'y', geo = ST_GeomFromText('POINT(9 9)'), bn = 0x09, lat = 'z'",
            copy.q()
        ))
        .await
        .unwrap();
        assert_ne!(row_hashes(&mut a, &copy.q(), &compared).await, want);
        q.ok(30, &format!("SET SESSION sql_mode = '{mode}'")).await;
        q.ok(31, "SET SESSION time_zone = '+00:00'").await;
        let update =
            copied_as_sql(&mut q, 32, &keys, &src, &select, session_mode, &values, &offsets, true).await.unwrap();
        let update = update.replace(&format!("`{}`", src.name), &format!("`{}`", copy.name));
        q.ok(33, &format!("SET SESSION sql_mode = '{other}'")).await;
        q.ok(34, "SET SESSION time_zone = '-03:00'").await;
        run_all(&mut q, 40, &update, Dialect::MySql(MySqlMode { ansi_quotes: false, ..other_mode })).await;
        assert_eq!(row_hashes(&mut a, &copy.q(), &compared).await, want, "UPDATE, {mode}:\n{update}");
        a.disconnect().await.unwrap();
        if n > 0 {
            continue;
        }
        // Refused: text read in latin1.
        let evs = q.run(50, &["SET NAMES latin1"]).await;
        let (latin1, _) = reported(&evs);
        let latin1 = latin1.expect("the session says its character set");
        assert_eq!(latin1.charset, "latin1");
        let refused =
            copied_as_sql(&mut q, 51, &keys, &src, "*", session_mode, &latin1, &offsets, false).await.unwrap_err();
        assert_eq!((refused.column.as_str(), refused.why), ("txt", NotWhole::Charset("latin1".into())));
        // Refused: text read in utf8mb3, where the emoji of row 2 arrives as `?`.
        let evs = q.run(52, &["SET NAMES utf8mb3"]).await;
        let (mb3, _) = reported(&evs);
        let mb3 = mb3.expect("the session says its character set");
        assert_eq!(mb3.charset, "utf8mb3");
        let refused =
            copied_as_sql(&mut q, 58, &keys, &src, "*", session_mode, &mb3, &offsets, false).await.unwrap_err();
        assert_eq!((refused.column.as_str(), refused.why), ("txt", NotWhole::Charset("utf8mb3".into())));
        let evs = q.run(59, &["SET NAMES utf8mb4"]).await;
        assert_eq!(reported(&evs).0.map(|v| v.charset).as_deref(), Some("utf8mb4"));
        // Refused: a zone with daylight saving, where rows 1 and 4 show the same time.
        match q.run(53, &["SET SESSION time_zone = 'Europe/Berlin'"]).await.last() {
            Some(DbEvent::Failed { error, .. }) => {
                let _ = writeln!(std::io::stderr(), "SKIPPED the Europe/Berlin part: no time zone tables ({error:?})");
            }
            _ => {
                let evs = q.run(54, &[&format!("SELECT ts FROM {} WHERE id IN (1, 4) ORDER BY id", src.q())]).await;
                let shown: Vec<_> = page_of(&evs).1.iter().map(|r| r[0].clone()).collect();
                assert_eq!(
                    shown,
                    [Some("2024-10-27 02:30:00.500".to_string()), Some("2024-10-27 02:30:00.000".to_string())]
                );
                let berlin =
                    datarig_core::driver::SessionValues { time_zone: "Europe/Berlin".into(), ..values.clone() };
                let refused = copied_as_sql(&mut q, 55, &keys, &src, "*", session_mode, &berlin, &offsets, false)
                    .await
                    .unwrap_err();
                assert_eq!((refused.column.as_str(), refused.why), ("ts", NotWhole::TimeZone("Europe/Berlin".into())));
            }
        }
        // Refused: a FLOAT (sent rounded: 16777215 shows as 16777200).
        let floats = Table::make(
            &admin,
            "golden_float",
            &["CREATE TABLE {t} (id INT PRIMARY KEY, f FLOAT)", "INSERT INTO {t} VALUES (1, 16777215), (2, 1.2345678)"],
        )
        .await;
        let keys = keys_of(&mut m).await.unwrap();
        let evs = q.run(56, &[&format!("SELECT f FROM {} ORDER BY id", floats.q())]).await;
        let shown: Vec<_> = page_of(&evs).1.iter().map(|r| r[0].clone()).collect();
        assert_eq!(shown, [Some("16777200".to_string()), Some("1.23457".to_string())], "rounded");
        let refused =
            copied_as_sql(&mut q, 57, &keys, &floats, "*", session_mode, &values, &offsets, false).await.unwrap_err();
        assert_eq!((refused.column.as_str(), refused.why), ("f", NotWhole::Float));
    }
}

/// A trigger's definition in the structure is for display: `ACTION_STATEMENT` gives its body
/// with the escapes of its string literals undone, so a literal with a doubled quote or a
/// backslash no longer reads as SQL (the DDL comes from `SHOW CREATE TRIGGER`).
#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_trigger_definition_is_for_display_only() {
    let test = "a_mysql_trigger_definition_is_for_display_only";
    let Some((url, admin)) = urls(test) else { return };
    let pid = std::process::id();
    let t = Table::make(
        &admin,
        "trigtext",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, s VARCHAR(40))",
            &format!(
                r"CREATE TRIGGER shop.zz_it_tt_{pid} BEFORE INSERT ON {{t}} FOR EACH ROW SET NEW.s = 'it''s \\ x'"
            ),
        ],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.triggers.len(), 1);
    // MariaDB gives the body as written.
    let body = if mariadb(&url).await {
        r"FOR EACH ROW SET NEW.s = 'it''s \ x'"
    } else {
        r"FOR EACH ROW SET NEW.s = 'it's \ x'"
    };
    assert!(s.triggers[0].definition.ends_with(body), "{}", s.triggers[0].definition);
}

/// A foreign key may be named `PRIMARY` (on a column with an index of its own): it is a
/// foreign key, not the primary key, so a table without one is copied as UPDATE by none. The
/// structure read says the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_key_named_primary_is_no_primary_key() {
    use datarig_core::driver::keys::{KeyMarks, NotUpdatable, update_source};
    let test = "a_foreign_key_named_primary_is_no_primary_key";
    let Some((url, admin)) = urls(test) else { return };
    // The table that references it first (both branches make it under this name).
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS shop.zz_it_fkp_child_{}", std::process::id())).await.unwrap();
    a.disconnect().await.unwrap();
    let parent = Table::make(&admin, "fkp_parent", &["CREATE TABLE {t} (a INT PRIMARY KEY)"]).await;
    if mariadb(&admin).await {
        // No constraint may be named `PRIMARY` there: the case cannot be made.
        let name = format!("shop.zz_it_fkp_child_{}", std::process::id());
        let _child = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {name}") };
        let mut a = side(&admin).await;
        a.query_drop(format!("DROP TABLE IF EXISTS {name}")).await.unwrap();
        let made = a
            .query_drop(format!(
                "CREATE TABLE {name} (x INT, v INT, KEY ix (x), CONSTRAINT `PRIMARY` FOREIGN KEY (x) REFERENCES {} (a))",
                parent.q()
            ))
            .await;
        a.disconnect().await.unwrap();
        assert!(matches!(&made, Err(mysql_async::Error::Server(e)) if e.code == 1280), "{made:?}");
        not_on_mariadb(test, "no foreign key may be named PRIMARY there, the server refuses the name");
        return;
    }
    let child = Table::make(
        &admin,
        "fkp_child",
        &[&format!(
            "CREATE TABLE {{t}} (x INT, v INT, KEY ix (x), CONSTRAINT `PRIMARY` FOREIGN KEY (x) REFERENCES {} (a))",
            parent.q()
        )],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let k = keys_of(&mut m).await.unwrap();
    assert_eq!(k.marks_by_name("shop", &child.name, "x"), KeyMarks { fk: true, ..KeyMarks::default() });
    let origin = |c: &str| {
        Some(datarig_core::driver::ColumnOrigin::Named {
            schema: "shop".into(),
            table: child.name.clone(),
            column: c.into(),
        })
    };
    let sql = format!("SELECT * FROM `shop`.`{}`", child.name);
    let mode = Dialect::MySql(MySqlMode::default());
    assert_eq!(
        update_source(mode, Some(&k), &[origin("x"), origin("v")], &["x", "v"], &sql).map(|p| p.keys),
        Err(NotUpdatable::NoPrimaryKey)
    );
    let s = structure_of(&mut m, &child.name).await.unwrap();
    assert!(s.primary_key.is_none(), "{:?}", s.primary_key);
    assert_eq!(s.foreign_keys.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["PRIMARY"]);
}

/// Code of the server's that changes the session: a procedure's `SET time_zone` and `SET NAMES`
/// are not reported by the server when it returns rows (no OK packet has them), so the session
/// asks after a `CALL` and says what it found; its `SET sql_mode` does not outlive it (a routine
/// runs in the mode it was made in); a stored function's and a trigger's are reported with the
/// statement that ran them, and said as well.
#[tokio::test(flavor = "multi_thread")]
async fn what_server_code_changes_in_the_session_is_followed() {
    let test = "what_server_code_changes_in_the_session_is_followed";
    let Some((url, admin)) = urls(test) else { return };
    let pid = std::process::id();
    let t = Table::make(&admin, "routine", &["CREATE TABLE {t} (id INT, ts TIMESTAMP NULL)"]).await;
    let (tz, names, mode, f) = (
        format!("zz_it_ptz_{pid}"),
        format!("zz_it_pnames_{pid}"),
        format!("zz_it_pmode_{pid}"),
        format!("zz_it_f_{pid}"),
    );
    let _tz = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{tz}") };
    let _names = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{names}") };
    let _mode = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{mode}") };
    let _f = Cleanup { url: admin.clone(), sql: format!("DROP FUNCTION IF EXISTS shop.{f}") };
    let mut a = side(&admin).await;
    for sql in [
        format!("DROP PROCEDURE IF EXISTS shop.{tz}"),
        format!("DROP PROCEDURE IF EXISTS shop.{names}"),
        format!("DROP PROCEDURE IF EXISTS shop.{mode}"),
        format!("DROP FUNCTION IF EXISTS shop.{f}"),
        format!(
            "CREATE PROCEDURE shop.{tz}() BEGIN SET time_zone = '+09:00'; SELECT NOW() AS now, @@time_zone AS zone; END"
        ),
        format!("CREATE PROCEDURE shop.{names}() BEGIN SET NAMES latin1; SELECT 'x' AS x; END"),
        format!("CREATE PROCEDURE shop.{mode}() BEGIN SET sql_mode = 'NO_BACKSLASH_ESCAPES'; END"),
        format!("CREATE FUNCTION shop.{f}() RETURNS INT DETERMINISTIC BEGIN SET time_zone = '+05:00'; RETURN 1; END"),
        format!("CREATE TRIGGER shop.zz_it_tr_{pid} BEFORE INSERT ON {} FOR EACH ROW SET time_zone = '+03:00'", t.q()),
    ] {
        a.query_drop(sql).await.unwrap();
    }
    a.disconnect().await.unwrap();
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    q.ok(1, "SET time_zone = '+00:00'").await;
    let zone = |evs: &[DbEvent]| reported(evs).0.map(|v| v.time_zone);
    let mut evs = q.run(2, &[&format!("CALL shop.{tz}()")]).await;
    // The run's events up to its first page; the session's report comes once the CALL ended.
    evs.extend(q.run(3, &["SELECT @@time_zone"]).await);
    assert_eq!(zone(&evs).as_deref(), Some("+09:00"), "{evs:?}");
    let mut evs = q.run(4, &[&format!("CALL shop.{names}()")]).await;
    evs.extend(q.run(5, &["SELECT 1"]).await);
    assert_eq!(reported(&evs).0.map(|v| v.charset).as_deref(), Some("latin1"), "{evs:?}");
    q.ok(6, "SET NAMES utf8mb4").await;
    // A routine runs in the sql mode it was made in, and the session's is back after it: no
    // change to say (the session asked, and the mode it found is the same).
    let mut evs = q.run(7, &[&format!("CALL shop.{mode}()")]).await;
    evs.extend(q.run(11, &["SELECT @@SESSION.sql_mode"]).await);
    assert!(reported(&evs).1.is_none(), "{evs:?}");
    let mode_now = page_of(&evs).1[0][0].clone().unwrap_or_default();
    assert!(!mode_now.contains("NO_BACKSLASH_ESCAPES"), "{mode_now}");
    let mut evs = q.run(8, &[&format!("SELECT shop.{f}()")]).await;
    evs.extend(q.run(9, &["SELECT 1"]).await);
    assert_eq!(zone(&evs).as_deref(), Some("+05:00"), "a stored function: {evs:?}");
    let mut evs = q.run(10, &[&format!("INSERT INTO {} (id) VALUES (1)", t.q())]).await;
    evs.extend(q.run(12, &["SELECT 1"]).await);
    assert_eq!(zone(&evs).as_deref(), Some("+03:00"), "a trigger: {evs:?}");
    // A procedure the text hides: an executable comment, a prepared statement. Its result is
    // said to be read in values not known, before its page.
    let not_known = |evs: &[DbEvent], id: u64| {
        let at = |pred: &dyn Fn(&DbEvent) -> bool| evs.iter().position(pred);
        let signal = at(&|e| matches!(e, DbEvent::ValuesNotKnown { id: i } if *i == id));
        let page = at(&|e| matches!(e, DbEvent::Page { id: i, .. } if *i == id));
        signal.is_some() && signal < page
    };
    let evs = q.run(13, &[&format!("CALL shop.{tz}()")]).await;
    assert!(not_known(&evs, 13), "{evs:?}");
    for (id, sql) in [(20, format!("/*! CALL shop.{tz}() */")), (30, "EXECUTE zz_it_s".to_string())] {
        q.ok(id, "SET time_zone = '+00:00'").await;
        q.ok(id + 1, &format!("PREPARE zz_it_s FROM 'CALL shop.{tz}()'")).await;
        let mut evs = q.run(id + 2, &[&sql]).await;
        assert!(not_known(&evs, id + 2), "{sql}: {evs:?}");
        evs.extend(q.run(id + 3, &["SELECT 1"]).await);
        assert_eq!(zone(&evs).as_deref(), Some("+09:00"), "{sql}: {evs:?}");
    }
}

/// A procedure whose result is stopped (a cancel while its rows are read) leaves the session's
/// values not known: what it changed is never taken for what the session had.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_procedure_leaves_the_values_not_known() {
    let test = "a_stopped_procedure_leaves_the_values_not_known";
    let Some((url, admin)) = urls(test) else { return };
    let pid = std::process::id();
    let t = numbers(&admin, "slowproc", 200_000).await;
    let p = format!("zz_it_pslow_{pid}");
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{p}() SQL SECURITY INVOKER BEGIN SET time_zone = '+09:00'; \
         SELECT a.id, a.v FROM {} a CROSS JOIN {} b LIMIT 2000000; END",
        t.q(),
        t.q()
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    q.ok(1, "SET time_zone = '+00:00'").await;
    // The procedure's rows as a statement before the last: read chunk by chunk, stopped after
    // the first. The procedure runs as the session's user (`SQL SECURITY INVOKER`), so the
    // cancel's `KILL QUERY` stops it and the session goes on (one that runs as another account
    // cannot be stopped so, see
    // `a_cancel_the_server_refuses_ends_the_session_instead_of_reading_on`).
    let statements = vec![format!("CALL shop.{p}()"), "SELECT 1".to_string()];
    q.session.send(DbCommand::Execute {
        max_rows: None,
        id: 2,
        statements,
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
    });
    let mut evs = Vec::new();
    loop {
        let ev = q.next(60).await;
        let first_rows = matches!(ev, DbEvent::StepRows { .. });
        let end =
            matches!(ev, DbEvent::Failed { id: 2, .. } | DbEvent::Done { id: 2, .. } | DbEvent::Page { id: 2, .. });
        evs.push(ev);
        if first_rows && evs.iter().filter(|e| matches!(e, DbEvent::StepRows { .. })).count() == 1 {
            q.session.cancel();
        }
        if end {
            break;
        }
    }
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::Cancelled, .. })), "{evs:?}");
    evs.extend(q.run(3, &["SELECT 1"]).await);
    let zone = reported(&evs).0.map(|v| v.time_zone);
    assert_ne!(zone.as_deref(), Some("+00:00"), "{evs:?}");
    assert!(zone.is_some(), "the session said its values are not known, or asked: {evs:?}");
}

// ── manual commit ──────────────────────────────────────────────────────────

impl Conn {
    /// Run `sql` as run `id` with manual commit (`opens`: the statements that open a
    /// transaction): its events up to its answer.
    async fn manual(&mut self, id: u64, sql: &[&str], opens: &[bool]) -> Vec<DbEvent> {
        let statements = sql.iter().map(|s| s.to_string()).collect();
        let tx = TxRule::Manual { steps: steps(opens), idle_timeout: Some(Duration::from_secs(60)) };
        self.session.send(DbCommand::Execute { max_rows: None, id, statements, paging: PagingMode::NoHold, tx });
        let mut evs = self.answer(id).await;
        evs.extend(self.settled().await);
        evs
    }

    /// End the open transaction (`EndTx` `id`): its answer and the state that follows.
    async fn end_tx(&mut self, id: u64, commit: bool) -> Vec<DbEvent> {
        self.session.send(DbCommand::EndTx { id, commit });
        let mut evs = vec![
            self.wait(|e| matches!(e, DbEvent::TxEnded { id: i, .. } | DbEvent::Failed { id: i, .. } if *i == id), 30)
                .await,
        ];
        evs.extend(self.settled().await);
        evs
    }

    /// The events that follow an answer: up to the answer of a request sent after it (a page of
    /// a result that is not there, answered with an empty one in its turn). Not after a result
    /// held open (more rows to come): the session then takes pages of that result only, and
    /// this request waits until the result ends, so the call would hang; such a run waits for
    /// its answer alone.
    async fn settled(&mut self) -> Vec<DbEvent> {
        const MARK: u64 = u64::MAX;
        self.session.send(DbCommand::FetchMore { id: MARK });
        let mut evs = Vec::new();
        loop {
            match self.next(60).await {
                DbEvent::Page { id: MARK, .. } => return evs,
                ev => evs.push(ev),
            }
        }
    }
}

/// The transaction events among `evs`, in their order.
fn tx_of(evs: &[DbEvent]) -> Vec<String> {
    evs.iter()
        .filter_map(|e| match e {
            DbEvent::ManualBegun { index, .. } => Some(format!("begun {index}")),
            DbEvent::ManualRolledBack { index, .. } => Some(format!("rolled back {index}")),
            DbEvent::RunRolledBack { .. } => Some("run rolled back".to_string()),
            DbEvent::Block(b) => Some(format!("block {b}")),
            DbEvent::TxOpen(b) => Some(format!("tx {b}")),
            DbEvent::TxEnded { outcome, .. } => Some(format!("ended {outcome:?}")),
            DbEvent::Autocommit(b) => Some(format!("autocommit {b}")),
            DbEvent::TxClosedBy { how, .. } => Some(format!("closed {how:?}")),
            _ => None,
        })
        .collect()
}

/// How many transactions connection `id` has open, once that is `want`, or after 5 s: the
/// server's own record of its current transaction (`performance_schema`, read live; InnoDB's
/// `information_schema.innodb_trx` is a cache the server refreshes only when nobody read it for
/// 100 ms, which the tests running at once keep from happening).
/// MariaDB keeps no record of transactions there by default: there, InnoDB's list, read as
/// `innodb_lists` says.
async fn open_transactions(a: &mut mysql_async::Conn, id: u64, want: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    let my = is_mariadb(a).await;
    let sql = if my {
        format!("SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = {id}")
    } else {
        format!(
            "SELECT COUNT(*) FROM performance_schema.events_transactions_current t \
             JOIN performance_schema.threads th ON th.THREAD_ID = t.THREAD_ID \
             WHERE th.PROCESSLIST_ID = {id} AND t.STATE = 'ACTIVE'"
        )
    };
    loop {
        let fresh = if my { Some(innodb_lists().await) } else { None };
        let n: u64 = a.query_first(sql.as_str()).await.unwrap().unwrap();
        drop(fresh);
        if n == want || Instant::now() > deadline {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What a query of another session reads (one value).
async fn seen(url: &str, sql: &str) -> String {
    let mut b = side(url).await;
    let v: String = b.query_first(sql).await.unwrap().unwrap();
    b.disconnect().await.unwrap();
    v
}

/// Manual commit: reads before the first write open nothing on the server; the write runs in a
/// transaction opened right before it (said with `ManualBegun`), which another session does not
/// see into until it is committed; a read after it in the run sees it; `EndTx` commits or rolls
/// back, and answers `NoTransaction` with none open.
#[tokio::test(flavor = "multi_thread")]
async fn manual_commit_opens_a_transaction_at_the_first_write_only() {
    let test = "manual_commit_opens_a_transaction_at_the_first_write";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "manual", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let q = t.q();
    let count = format!("SELECT CAST(COUNT(*) AS CHAR) FROM {q}");
    // Reads only: autocommit, nothing open on the server.
    let evs = c.manual(1, &[&format!("SELECT * FROM {q}"), "SELECT 1"], &[false, false]).await;
    assert!(tx_of(&evs).is_empty(), "{evs:?}");
    assert_eq!(open_transactions(&mut a, id, 0).await, 0);
    // A read, a write, a read: the transaction opens at the write, the last read sees it.
    let insert = format!("INSERT INTO {q} VALUES (1)");
    let evs = c.manual(2, &[&count, &insert, &count], &[false, true, false]).await;
    assert_eq!(tx_of(&evs), ["begun 1", "block true", "tx true"], "{evs:?}");
    let first_rows: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            DbEvent::StepRows { index: 0, rows, .. } => Some(rows.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(first_rows, [vec![vec![Some("0".to_string())]]], "{evs:?}");
    assert_eq!(
        page_of(&evs[..evs.iter().rposition(|e| matches!(e, DbEvent::Page { .. })).unwrap() + 1]).1,
        &vec![vec![Some("1".to_string())]]
    );
    assert_eq!(open_transactions(&mut a, id, 1).await, 1, "the transaction is open on the server");
    assert_eq!(seen(&url, &count).await, "0", "another session does not see it");
    // A later write joins it.
    let evs = c.manual(3, &[&format!("INSERT INTO {q} VALUES (2)")], &[true]).await;
    assert!(tx_of(&evs).is_empty(), "{evs:?}");
    assert_eq!(tx_of(&c.end_tx(4, true).await), ["ended Committed", "block false", "tx false"]);
    assert_eq!(open_transactions(&mut a, id, 0).await, 0);
    assert_eq!(seen(&url, &count).await, "2", "committed");
    // Rolled back.
    let evs = c.manual(5, &[&format!("DELETE FROM {q}")], &[true]).await;
    assert_eq!(tx_of(&evs), ["begun 0", "block true", "tx true"], "{evs:?}");
    // A result held in it (far longer than a page) ends first.
    // (Its answer only: a held result waits for its own pages, not for the mark of `settled`.)
    let tx = TxRule::Manual { steps: steps(&[false]), idle_timeout: None };
    let statements = vec!["SELECT * FROM shop.events".to_string()];
    c.session.send(DbCommand::Execute { max_rows: None, id: 50, statements, paging: PagingMode::NoHold, tx });
    let evs = c.answer(50).await;
    assert!(page_of(&evs).2, "{evs:?}");
    assert_eq!(tx_of(&c.end_tx(6, false).await), ["ended RolledBack", "block false", "tx false"]);
    assert_eq!(seen(&url, &count).await, "2", "rolled back");
    // None open: refused, nothing sent.
    let evs = c.end_tx(7, true).await;
    assert!(matches!(evs[..], [DbEvent::Failed { id: 7, error: DbError::NoTransaction, .. }]), "{evs:?}");
    c.ok(8, "SELECT 1").await;
    a.disconnect().await.unwrap();
}

/// A first write that fails leaves no transaction (rolled back at once); a statement that fails
/// in an open transaction is undone alone (the run's statements before it keep what they did,
/// and the transaction stays); a statement that commits implicitly ends it.
#[tokio::test(flavor = "multi_thread")]
async fn manual_commit_failures_and_implicit_commits() {
    let test = "manual_commit_failures_and_implicit_commits";
    let Some((url, admin)) = urls(test) else { return };
    let t =
        Table::make(&admin, "mfail", &["CREATE TABLE {t} (id INT PRIMARY KEY)", "INSERT INTO {t} VALUES (1)"]).await;
    let _x = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {}_x", t.q()) };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS {}_x", t.q())).await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let q = t.q();
    let count = format!("SELECT CAST(COUNT(*) AS CHAR) FROM {q}");
    let evs = c.manual(1, &[&format!("INSERT INTO {q} VALUES (1)")], &[true]).await;
    assert!(matches!(failures(&evs, 1)[..], [DbEvent::Failed { error: DbError::Server(_), .. }]), "{evs:?}");
    assert_eq!(tx_of(&evs), ["rolled back 0"], "never said open: {evs:?}");
    assert_eq!(open_transactions(&mut a, id, 0).await, 0, "no transaction left");
    // Open, then a run whose second statement fails: its first one stays, the transaction too.
    c.manual(2, &[&format!("INSERT INTO {q} VALUES (10)")], &[true]).await;
    let evs = c
        .manual(3, &[&format!("INSERT INTO {q} VALUES (11)"), &format!("INSERT INTO {q} VALUES (1)")], &[true, true])
        .await;
    assert_eq!(failures(&evs, 3).len(), 1, "{evs:?}");
    assert!(tx_of(&evs).is_empty(), "the transaction stays: {evs:?}");
    assert_eq!(rows_in(&mut c, 4, &q).await, "3", "1, 10 and 11");
    assert_eq!(seen(&url, &count).await, "1", "not committed");
    // DDL commits it implicitly (the app asks first; the flags say it ended).
    let evs = c.manual(5, &[&format!("CREATE TABLE {q}_x (a INT)")], &[false]).await;
    assert_eq!(tx_of(&evs), ["closed Committed", "block false", "tx false"], "{evs:?}");
    assert_eq!(seen(&url, &count).await, "3", "committed by the DDL");
    // A DDL flagged by mistake opens nothing either.
    let evs = c.manual(6, &[&format!("DROP TABLE {q}_x")], &[true]).await;
    assert!(tx_of(&evs).is_empty(), "{evs:?}");
    assert_eq!(open_transactions(&mut a, id, 0).await, 0);
    a.disconnect().await.unwrap();
}

/// Wait (at most 30 s) until connection `other` waits for a row lock connection `ours` holds, as
/// the server shows it.
async fn waits_for_row(a: &mut mysql_async::Conn, other: u64, ours: u64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !waits_on(a, other, ours).await.iter().any(|w| w.starts_with("row lock of ")) {
        assert!(Instant::now() < deadline, "connection {other} never waited for a row of {ours}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A deadlock between two sessions: the server rolls back the whole transaction of the one it
/// picks (here the manual one, which changed less): its failure is the server's error 1213, and
/// the block is said closed after it. Nothing of the transaction is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_deadlock_ends_the_manual_transaction_and_says_so() {
    let test = "a_deadlock_ends_the_manual_transaction";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "deadlock", 200).await;
    let _end = EndSessions { admin: admin.clone(), test };
    let q = t.q();
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let mut b = side(&url).await;
    let b_id = u64::from(b.id());
    b.query_drop("START TRANSACTION").await.unwrap();
    b.query_drop(format!("UPDATE {q} SET v = 'b' WHERE id >= 2")).await.unwrap();
    let evs = c.manual(1, &[&format!("UPDATE {q} SET v = 'c' WHERE id = 1")], &[true]).await;
    assert_eq!(tx_of(&evs), ["begun 0", "block true", "tx true"], "{evs:?}");
    // The manual session waits for the other's row, then the other for its: a deadlock.
    let tx = TxRule::Manual { steps: steps(&[true]), idle_timeout: None };
    let statements = vec![format!("UPDATE {q} SET v = 'c' WHERE id = 2")];
    c.session.send(DbCommand::Execute { max_rows: None, id: 2, statements, paging: PagingMode::NoHold, tx });
    waits_for_row(&mut a, id, b_id).await;
    b.query_drop(format!("UPDATE {q} SET v = 'b' WHERE id = 1")).await.expect("the other session goes on");
    let mut evs = c.answer(2).await;
    evs.extend(c.settled().await);
    match failures(&evs, 2)[..] {
        [DbEvent::Failed { error: DbError::Server(m), cancelled: false, .. }] => {
            assert!(m.starts_with("ERROR 1213 "), "{m}")
        }
        _ => panic!("{evs:?}"),
    }
    assert_eq!(tx_of(&evs), ["closed RolledBack", "block false", "tx false"], "the server ended it: {evs:?}");
    b.query_drop("COMMIT").await.unwrap();
    assert_eq!(seen(&url, &format!("SELECT v FROM {q} WHERE id = 1")).await, "b", "nothing of it is left");
    let evs = c.end_tx(3, true).await;
    assert!(matches!(evs[..], [DbEvent::Failed { error: DbError::NoTransaction, .. }]), "{evs:?}");
    // In the run that opened it, once said open: the server's end, never the driver's rollback.
    b.query_drop("START TRANSACTION").await.unwrap();
    b.query_drop(format!("UPDATE {q} SET v = 'b2' WHERE id >= 2")).await.unwrap();
    let tx = TxRule::Manual { steps: steps(&[true, true]), idle_timeout: None };
    let statements =
        vec![format!("UPDATE {q} SET v = 'c' WHERE id = 1"), format!("UPDATE {q} SET v = 'c' WHERE id = 2")];
    c.session.send(DbCommand::Execute { max_rows: None, id: 4, statements, paging: PagingMode::NoHold, tx });
    // Only once the manual session holds row 1 and waits for row 2: before, the other session
    // would take row 1 first, and the manual one wait for it until its lock wait ran out.
    waits_for_row(&mut a, id, b_id).await;
    b.query_drop(format!("UPDATE {q} SET v = 'b2' WHERE id = 1")).await.expect("the other session goes on");
    let mut evs = c.answer(4).await;
    evs.extend(c.settled().await);
    assert_eq!(
        tx_of(&evs),
        ["begun 0", "block true", "tx true", "closed RolledBack", "block false", "tx false"],
        "{evs:?}"
    );
    b.query_drop("COMMIT").await.unwrap();
    b.disconnect().await.unwrap();
    a.disconnect().await.unwrap();
}

/// A lock wait timeout (1205) and a cancel (`KILL QUERY`) inside the manual transaction undo
/// only their statement: the transaction stays open with what it did. A cancel of the run that
/// opened it rolls it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_wait_timeout_or_a_cancel_keeps_the_manual_transaction() {
    let test = "a_lock_wait_timeout_or_a_cancel_keeps";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "lockwait", 10).await;
    let _end = EndSessions { admin: admin.clone(), test };
    let q = t.q();
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.ok(1, "SET SESSION innodb_lock_wait_timeout = 1").await;
    let mut b = side(&url).await;
    b.query_drop("START TRANSACTION").await.unwrap();
    b.query_drop(format!("UPDATE {q} SET v = 'b' WHERE id = 2")).await.unwrap();
    c.manual(2, &[&format!("UPDATE {q} SET v = 'c' WHERE id = 1")], &[true]).await;
    let evs = c.manual(3, &[&format!("UPDATE {q} SET v = 'c' WHERE id = 2")], &[true]).await;
    match failures(&evs, 3)[..] {
        [DbEvent::Failed { error: DbError::LockTimeout(m), .. }] => assert!(m.starts_with("ERROR 1205 "), "{m}"),
        _ => panic!("{evs:?}"),
    }
    assert!(tx_of(&evs).is_empty(), "the transaction stays: {evs:?}");
    b.query_drop("ROLLBACK").await.unwrap();
    b.disconnect().await.unwrap();
    // A cancel in it.
    let tx = TxRule::Manual { steps: steps(&[true]), idle_timeout: None };
    let statements = vec![format!("UPDATE {q} SET v = CONCAT(v, SLEEP(30)) WHERE id = 3")];
    c.session.send(DbCommand::Execute {
        max_rows: None,
        id: 4,
        statements: statements.clone(),
        paging: PagingMode::NoHold,
        tx: tx.clone(),
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    c.session.cancel();
    let mut evs = c.answer(4).await;
    evs.extend(c.settled().await);
    assert!(matches!(failures(&evs, 4)[..], [DbEvent::Failed { cancelled: true, .. }]), "{evs:?}");
    assert!(tx_of(&evs).is_empty(), "the transaction stays: {evs:?}");
    assert_eq!(rows_in(&mut c, 5, &format!("{q} WHERE v = 'c'")).await, "1", "what it did stays");
    assert_eq!(tx_of(&c.end_tx(6, false).await), ["ended RolledBack", "block false", "tx false"]);
    // A cancel of the run that opened it: rolled back at once.
    c.session.send(DbCommand::Execute { max_rows: None, id: 7, statements, paging: PagingMode::NoHold, tx });
    tokio::time::sleep(Duration::from_millis(500)).await;
    c.session.cancel();
    let mut evs = c.answer(7).await;
    evs.extend(c.settled().await);
    assert!(matches!(failures(&evs, 7)[..], [DbEvent::Failed { cancelled: true, .. }]), "{evs:?}");
    assert_eq!(tx_of(&evs), ["rolled back 0"], "{evs:?}");
    assert_eq!(open_transactions(&mut a, id, 0).await, 0);
    a.disconnect().await.unwrap();
}

/// Inside the manual transaction an `EXPLAIN ANALYZE` keeps what the transaction did and nothing
/// of its own, and a count counts in the transaction.
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_and_counts_inside_the_manual_transaction() {
    let test = "explain_analyze_and_counts_inside_the_manual";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "mexplain", 10).await;
    let q = t.q();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = c.manual(1, &[&format!("DELETE FROM {q} WHERE id = 1")], &[true]).await;
    assert_eq!(tx_of(&evs), ["begun 0", "block true", "tx true"], "{evs:?}");
    let delete = format!("EXPLAIN ANALYZE DELETE x FROM {q} x JOIN {q} y ON y.id = x.id WHERE x.id > 5");
    let evs = c.manual(2, &[&delete], &[false]).await;
    if mariadb(&url).await {
        // Refused, the transaction as it was.
        assert!(no_plan(evs.iter().find(|e| matches!(e, DbEvent::Failed { .. }))), "{evs:?}");
        not_on_mariadb(test, NO_PLANS);
    } else {
        assert!(
            page_of(&evs[..evs.iter().rposition(|e| matches!(e, DbEvent::Page { .. })).unwrap() + 1]).1[0][0].is_some()
        );
    }
    assert!(tx_of(&evs).is_empty(), "{evs:?}");
    assert_eq!(rows_in(&mut c, 3, &q).await, "9");
    let sql = format!("SELECT COUNT(*) FROM (\nSELECT id FROM {q}\n) AS datarig_count");
    assert_eq!(count(&mut c, 4, sql).await, (Ok(9), true));
    assert_eq!(tx_of(&c.end_tx(5, false).await), ["ended RolledBack", "block false", "tx false"]);
    assert_eq!(rows_in(&mut c, 6, &q).await, "10");
}

/// A connection cut while the manual transaction is open: the session is lost, and the server
/// rolled the transaction back.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_connection_loses_the_manual_transaction() {
    let test = "a_cut_connection_loses_the_manual";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "mcut", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let q = t.q();
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    c.manual(1, &[&format!("INSERT INTO {q} VALUES (1)")], &[true]).await;
    a.query_drop(format!("KILL {id}")).await.unwrap();
    c.wait(|e| matches!(e, DbEvent::Lost { .. }), 10).await;
    thread_ends(&mut a, id, 10).await;
    assert_eq!(seen(&url, &format!("SELECT CAST(COUNT(*) AS CHAR) FROM {q}")).await, "0");
    a.disconnect().await.unwrap();
}

/// A user's `SET autocommit = 0` is said, and the transaction every statement then opens shows
/// open; `SET autocommit = 1` is said too.
#[tokio::test(flavor = "multi_thread")]
async fn autocommit_turned_off_by_the_user_is_said() {
    let Some(url) = my_url("autocommit_turned_off_by_the_user_is_said") else { return };
    let mut c = Conn::open(&url, SessionRole::Query, false, "autocommit").await;
    assert_eq!(tx_of(&c.manual(1, &["SET autocommit = 0"], &[false]).await), ["autocommit false"]);
    // A read of a table opens one (`SELECT 1` reads none, and opens none).
    let read = "SELECT COUNT(*) FROM shop.users";
    assert_eq!(tx_of(&c.manual(2, &[read], &[false]).await), ["block true", "tx true"]);
    assert_eq!(tx_of(&c.end_tx(3, true).await), ["ended Committed", "block false", "tx false"]);
    assert_eq!(tx_of(&c.manual(4, &["SET autocommit = 1"], &[false]).await), ["autocommit true"]);
    assert!(tx_of(&c.manual(5, &[read], &[false]).await).is_empty());
}

/// A manual commit run's steps: `true` opens a transaction, `false` runs as it is.
fn steps(opens: &[bool]) -> Vec<datarig_core::driver::TxStep> {
    use datarig_core::driver::TxStep;
    opens.iter().map(|&o| if o { TxStep::Open } else { TxStep::AsIs }).collect()
}

/// A switch of transaction inside the run that opened one (the user's `BEGIN`, which commits
/// it implicitly; `COMMIT AND CHAIN`): a later failure of the run rolls nothing back (the work
/// before the switch is committed, the block open now is the user's), and the implicit commit
/// is said as the server's.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_switched_in_the_opening_run_is_never_rolled_back_by_the_session() {
    let test = "a_transaction_switched_in_the_opening_run";
    let Some((url, admin)) = urls(test) else { return };
    let t =
        Table::make(&admin, "mswitch", &["CREATE TABLE {t} (id INT PRIMARY KEY)", "INSERT INTO {t} VALUES (0)"]).await;
    let q = t.q();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let count = format!("SELECT CAST(COUNT(*) AS CHAR) FROM {q}");
    let dup = format!("INSERT INTO {q} VALUES (0)");
    let evs = c.manual(1, &[&format!("INSERT INTO {q} VALUES (1)"), "BEGIN", &dup], &[true, false, true]).await;
    assert_eq!(failures(&evs, 1).len(), 1, "{evs:?}");
    assert_eq!(
        tx_of(&evs),
        ["begun 0", "block true", "tx true", "closed Committed", "block false", "tx false", "block true", "tx true"],
        "{evs:?}"
    );
    assert_eq!(seen(&url, &count).await, "2", "the first row is committed");
    assert_eq!(tx_of(&c.end_tx(2, false).await), ["ended RolledBack", "block false", "tx false"]);
    let evs =
        c.manual(3, &[&format!("INSERT INTO {q} VALUES (2)"), "COMMIT AND CHAIN", &dup], &[true, false, true]).await;
    assert_eq!(failures(&evs, 3).len(), 1, "{evs:?}");
    assert_eq!(
        tx_of(&evs),
        ["begun 0", "block true", "tx true", "block false", "tx false", "block true", "tx true"],
        "no rollback: {evs:?}"
    );
    assert_eq!(seen(&url, &count).await, "3", "the row before the chain is committed");
    assert_eq!(tx_of(&c.end_tx(4, false).await), ["ended RolledBack", "block false", "tx false"]);
}

/// Without autocommit a failed statement may open a transaction: the session asks, and says it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_without_autocommit_asks_whether_a_transaction_opened() {
    let test = "a_failure_without_autocommit_asks";
    let Some((url, admin)) = urls(test) else { return };
    let t =
        Table::make(&admin, "mnoauto", &["CREATE TABLE {t} (id INT PRIMARY KEY)", "INSERT INTO {t} VALUES (1)"]).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    assert_eq!(tx_of(&c.manual(1, &["SET autocommit = 0"], &[false]).await), ["autocommit false"]);
    let evs = c.manual(2, &[&format!("INSERT INTO {} VALUES (1)", t.q())], &[false]).await;
    assert_eq!(failures(&evs, 2).len(), 1, "{evs:?}");
    assert_eq!(tx_of(&evs), ["block true", "tx true"], "{evs:?}");
    assert_eq!(tx_of(&c.end_tx(3, false).await), ["ended RolledBack", "block false", "tx false"]);
}

/// The statement that opens the transaction returns a result read on (a locking read longer
/// than a page): the transaction is said open with its first page, and `EndTx` ends the result
/// first.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_result_of_the_opening_statement_says_the_transaction_open() {
    let test = "a_held_result_of_the_opening_statement";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "mheld", 700).await;
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let tx = TxRule::Manual { steps: steps(&[true]), idle_timeout: None };
    let statements = vec![format!("SELECT * FROM {} FOR UPDATE", t.q())];
    c.session.send(DbCommand::Execute { max_rows: None, id: 1, statements, paging: PagingMode::NoHold, tx });
    let evs = c.answer(1).await;
    assert!(page_of(&evs).2, "held, more to come: {evs:?}");
    assert_eq!(tx_of(&evs), ["begun 0", "block true", "tx true"], "{evs:?}");
    assert_eq!(open_transactions(&mut a, id, 1).await, 1);
    assert_eq!(tx_of(&c.end_tx(2, true).await), ["ended Committed", "block false", "tx false"]);
    assert_eq!(open_transactions(&mut a, id, 0).await, 0);
    a.disconnect().await.unwrap();
}

/// A statement that commits implicitly and then fails (`CREATE TABLE` of a table that exists):
/// MySQL committed the open transaction before it ran, so that is what is said (never a
/// rollback), and another session sees the work; also in the run that opened the transaction.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_statement_that_commits_implicitly_says_the_transaction_committed() {
    let test = "a_failed_statement_that_commits_implicitly";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(&admin, "mddlfail", &["CREATE TABLE {t} (id INT PRIMARY KEY)"]).await;
    let q = t.q();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let count = format!("SELECT CAST(COUNT(*) AS CHAR) FROM {q}");
    let exists = format!("CREATE TABLE {q} (id INT)");
    let evs = c.manual(1, &[&format!("INSERT INTO {q} VALUES (1)")], &[true]).await;
    assert_eq!(tx_of(&evs), ["begun 0", "block true", "tx true"], "{evs:?}");
    let evs = c.manual(2, &[&exists], &[false]).await;
    match failures(&evs, 2)[..] {
        [DbEvent::Failed { error: DbError::Server(m), .. }] => assert!(m.starts_with("ERROR 1050 "), "{m}"),
        _ => panic!("{evs:?}"),
    }
    assert_eq!(tx_of(&evs), ["closed Committed", "block false", "tx false"], "{evs:?}");
    assert_eq!(seen(&url, &count).await, "1", "committed");
    // In the run that opened it: committed too, never rolled back by the session.
    let evs = c.manual(3, &[&format!("INSERT INTO {q} VALUES (2)"), &exists], &[true, false]).await;
    assert_eq!(failures(&evs, 3).len(), 1, "{evs:?}");
    assert_eq!(
        tx_of(&evs),
        ["begun 0", "block true", "tx true", "closed Committed", "block false", "tx false"],
        "{evs:?}"
    );
    assert_eq!(seen(&url, &count).await, "2", "committed");
}

/// The lock wait limit is the query session's, for both kinds of locks (`lock_wait_timeout`,
/// `innodb_lock_wait_timeout`; the metadata session keeps its own 2 s), and the server's idle
/// limit every session's given one (`wait_timeout`). A statement waiting for a row another
/// connection locked is cut short (`LockTimeout`) and the session stays.
#[tokio::test(flavor = "multi_thread")]
async fn the_lock_wait_limit_cuts_a_wait_short_and_the_limits_are_the_sessions() {
    let test = "the_lock_wait_limit_cuts_a_wait_short";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "lockcut", 3).await;
    let _end = EndSessions { admin: admin.clone(), test };
    let mut a = side(&admin).await;
    let limits =
        |role| opts(role, test).lock_wait(Some(Duration::from_secs(1))).server_idle(Some(Duration::from_secs(420)));
    let mut c = Conn::open_opts(&url, SessionRole::Query, limits(SessionRole::Query)).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    for (name, want) in [("lock_wait_timeout", "1"), ("innodb_lock_wait_timeout", "1"), ("wait_timeout", "420")] {
        assert_eq!(variable_of(&mut a, id, name).await.as_deref(), Some(want), "{name}");
    }
    let mut m = Conn::open_opts(&url, SessionRole::Meta, limits(SessionRole::Meta)).await;
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    let mid = only_session(&mut a, SessionRole::Meta, test).await;
    assert_eq!(variable_of(&mut a, mid, "lock_wait_timeout").await.as_deref(), Some("2"), "the metadata session's own");
    assert_eq!(variable_of(&mut a, mid, "wait_timeout").await.as_deref(), Some("420"));
    let q = t.q();
    let mut b = side(&url).await;
    b.query_drop("START TRANSACTION").await.unwrap();
    b.query_drop(format!("UPDATE {q} SET v = 'b' WHERE id = 2")).await.unwrap();
    let start = Instant::now();
    let evs = c.run(1, &[&format!("UPDATE {q} SET v = 'c' WHERE id = 2")]).await;
    match failures(&evs, 1)[..] {
        [DbEvent::Failed { error: DbError::LockTimeout(m), .. }] => assert!(m.starts_with("ERROR 1205 "), "{m}"),
        _ => panic!("{evs:?}"),
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
    b.query_drop("ROLLBACK").await.unwrap();
    b.disconnect().await.unwrap();
    c.ok(2, "SELECT 1").await;
    a.disconnect().await.unwrap();
}

/// A session idle past the server's idle limit is ended by the server, which says why (MySQL
/// 8.0.24 and later): `Lost` with `IdleSessionTimeout`.
#[tokio::test(flavor = "multi_thread")]
async fn the_servers_idle_limit_ends_an_idle_session() {
    let test = "the_servers_idle_limit_ends_an_idle";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let o = opts(SessionRole::Query, test).server_idle(Some(Duration::from_secs(2)));
    let mut c = Conn::open_opts(&url, SessionRole::Query, o).await;
    c.ok(1, "SELECT 1").await;
    let lost = c.wait(|e| matches!(e, DbEvent::Lost { .. }), 20).await;
    if mariadb(&url).await {
        // It closes the connection without a word: lost, the reason not known.
        assert!(matches!(lost, DbEvent::Lost { error: DbError::Closed }), "{lost:?}");
        not_on_mariadb(test, "no reason is given for an idle session it ends, the server sends none");
        return;
    }
    let DbEvent::Lost { error: DbError::IdleSessionTimeout(m) } = lost else { panic!("{lost:?}") };
    assert!(m.starts_with("ERROR 4031 "), "{m}");
}

// ── session presets: what a query session starts with ──────────

/// A session of `role` for test `test` whose options start it with `sql`: connected with its
/// first `Language` (what its text is read in once its statements ran), or why not (no
/// `Connected` came before the failure).
async fn starting(
    url: &str,
    role: SessionRole,
    test: &str,
    read_only: bool,
    sql: &[&str],
) -> Result<(Conn, Option<Language>), DbError> {
    use datarig_core::driver::SessionStatement;
    let sql =
        sql.iter().map(|s| SessionStatement { sql: s.to_string(), per_transaction: None, identity: false }).collect();
    let o = opts(role, test).read_only(read_only).session_sql(sql);
    let (tx, mut rx) = unbounded_channel();
    let session = MyDriver.connect(&profile(url), role, o, tx);
    let mut language = None;
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Language(l)) => language = Some(l),
            Some(DbEvent::Connected) => return Ok((Conn { session, rx }, language)),
            Some(DbEvent::ConnectFailed { error, .. }) => return Err(error),
            Some(_) => {}
            None => panic!("closed"),
        }
    }
}

/// A query session starts with its statements in order (a later one of the same setting wins),
/// and what it is read in follows them (`sql_mode` with `ANSI_QUOTES`); a metadata session gets
/// none of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_session_starts_with_its_session_statements() {
    let test = "a_query_session_starts_with_its_session_statements";
    let Some(url) = my_url(test) else { return };
    let sql = [
        "SET SESSION group_concat_max_len = 4096",
        "SET SESSION sql_mode = CONCAT(@@sql_mode, ',ANSI_QUOTES')",
        "SET @@session.group_concat_max_len = 8192",
    ];
    let (mut c, lang) = starting(&url, SessionRole::Query, test, false, &sql).await.expect("connects");
    let Some(Language::Sql(Dialect::MySql(mode) | Dialect::MariaDb(mode))) = lang else { panic!("{lang:?}") };
    assert!(mode.ansi_quotes, "the classifier reads the session's mode");
    let ev = c.ok(1, "SELECT @@session.group_concat_max_len, @@session.sql_mode").await;
    let DbEvent::Page { rows, .. } = ev else { panic!("{ev:?}") };
    let cell = |i: usize| rows[0][i].clone().unwrap_or_default();
    assert_eq!(cell(0), "8192", "the later one");
    assert!(cell(1).contains("ANSI_QUOTES"), "{}", cell(1));
    // The metadata session never gets them.
    let (_m, lang) = starting(&url, SessionRole::Meta, test, false, &sql).await.expect("connects");
    let Some(Language::Sql(Dialect::MySql(mode) | Dialect::MariaDb(mode))) = lang else { panic!("{lang:?}") };
    assert!(!mode.ansi_quotes, "the account's own mode");
}

/// Every event of a session of `role` for test `test` that starts with `sql`, up to its
/// `Connected`; and the session.
async fn start_events(url: &str, test: &str, sql: &[&str]) -> (Conn, Vec<DbEvent>) {
    use datarig_core::driver::SessionStatement;
    let sql =
        sql.iter().map(|s| SessionStatement { sql: s.to_string(), per_transaction: None, identity: false }).collect();
    let o = opts(SessionRole::Query, test).session_sql(sql);
    let (tx, mut rx) = unbounded_channel();
    let session = MyDriver.connect(&profile(url), SessionRole::Query, o, tx);
    let mut evs = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Connected) => return (Conn { session, rx }, evs),
            Some(DbEvent::ConnectFailed { error, .. }) => panic!("{error:?}"),
            Some(ev) => evs.push(ev),
            None => panic!("closed"),
        }
    }
}

/// What decides whether a query session's reads lock rows comes before its `Connected`, as its
/// start-up statements left it: the level they set and autocommit they turned off; a level they
/// set for the next transaction only is not known.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_up_state_comes_before_connected() {
    use datarig_core::driver::Isolation;
    let test = "the_start_up_state_comes_before_connected";
    let Some(url) = my_url(test) else { return };
    let sql = ["SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE", "SET SESSION autocommit = 0"];
    let (mut c, evs) = start_events(&url, test, &sql).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::Serializable)), "{evs:?}");
    assert!(evs.iter().any(|e| matches!(e, DbEvent::Autocommit(false))), "{evs:?}");
    // The session goes on with it: no change to say after a statement.
    let evs = c.run(1, &["SELECT 1"]).await;
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Autocommit(_))), "{evs:?}");
    c.ok(2, "ROLLBACK").await;
    let (_c, evs) = start_events(&url, test, &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "the next transaction's: {evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Autocommit(_))), "{evs:?}");
}

/// A start-up statement is judged again on the server's own engine once the session has said
/// which it is: one that calls a function only MySQL provides (`BIN_TO_UUID`) starts a session on
/// MySQL, and on MariaDB (where the name would be a stored function's) fails the connect before
/// anything is sent, saying the engine does not take it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_up_statement_is_judged_on_the_servers_own_engine() {
    use datarig_core::sql::risk::SetProblem;
    let test = "a_start_up_statement_is_judged_on_the_servers_own_engine";
    let Some(url) = my_url(test) else { return };
    let maria = mariadb(&url).await;
    let sql = ["SET @zz_id = BIN_TO_UUID(UUID_TO_BIN('0e8d4c7a-1c2b-11ee-9d6a-0242ac120002'))"];
    match (maria, starting(&url, SessionRole::Query, test, false, &sql).await) {
        (false, Ok((mut c, _))) => {
            let ev = c.ok(1, "SELECT @zz_id").await;
            let DbEvent::Page { rows, .. } = ev else { panic!("{ev:?}") };
            assert_eq!(rows[0][0].as_deref(), Some("0e8d4c7a-1c2b-11ee-9d6a-0242ac120002"));
        }
        (true, Err(DbError::SessionSql { index: 0, error, .. })) => {
            assert_eq!(*error, DbError::StartupRefused(SetProblem::Writes));
        }
        (maria, other) => panic!("MariaDB {maria}: {:?}", other.map(|_| "connected")),
    }
}

/// A start-up statement the server refuses fails the connect (which one, the server's words);
/// a read-only session is checked after them, so one that turned read-only off (which the app
/// never sends) fails it too.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_start_up_statement_fails_the_connect() {
    let test = "a_failing_start_up_statement_fails_the_connect";
    let Some(url) = my_url(test) else { return };
    let sql = ["SET SESSION group_concat_max_len = 4096", "SET SESSION no_such_variable = 1"];
    match starting(&url, SessionRole::Query, test, false, &sql).await {
        Err(DbError::SessionSql { index: 1, statement, error }) => {
            assert_eq!(statement, sql[1]);
            assert!(error.raw().contains("no_such_variable"), "{error:?}");
        }
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("connected"),
    }
    let off = tx_names(&url, "SET SESSION transaction_read_only = 0").await;
    match starting(&url, SessionRole::Query, test, true, &[off.as_str()]).await {
        Err(DbError::Connection(f)) => assert!(f.detail.contains("read-only"), "{f:?}"),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("a read-only session connected read-write"),
    }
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

/// The values of column `x` of `table`, in order.
async fn xs(admin: &str, table: &str) -> Vec<i64> {
    let mut a = side(admin).await;
    a.query(format!("SELECT x FROM {table} ORDER BY x")).await.unwrap()
}

/// A Ctrl+C while a run waits for the connection cancels that run: it is answered cancelled and
/// never reaches the server, and the run after it is not touched.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_of_a_queued_run_stops_that_run_and_no_later_one() {
    let test = "a_cancel_of_a_queued_run_stops_that_run_and_no_later_one";
    let Some((_, admin)) = urls(test) else { return };
    let t = format!("shop.zz_it_cancelq_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {t}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS {t}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE {t} (x int PRIMARY KEY)")).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::start(&admin, SessionRole::Query, false, test);
    c.session.send(execute(1, &format!("INSERT INTO {t} VALUES (1)")));
    c.session.cancel();
    let evs = c.answer(1).await;
    let last = evs.last().unwrap();
    assert!(matches!(last, DbEvent::Failed { error: DbError::Cancelled, cancelled: true, .. }), "{evs:?}");
    c.ok(2, &format!("INSERT INTO {t} VALUES (2)")).await;
    assert_eq!(xs(&admin, &t).await, [2], "only the run after it ran");
}

/// A count cancelled and asked again has the same id, and is another run: it is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_asked_again_after_a_cancel_is_not_cancelled() {
    let test = "a_count_asked_again_after_a_cancel_is_not_cancelled";
    let Some((_, admin)) = urls(test) else { return };
    let t = format!("shop.zz_it_cancelc_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {t}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS {t}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE {t} (x int PRIMARY KEY)")).await.unwrap();
    a.disconnect().await.unwrap();
    let sql = format!("SELECT count(*) FROM {t}");
    let mut c = Conn::start(&admin, SessionRole::Query, false, test);
    c.session.send(DbCommand::Count { id: 7, sql: sql.clone(), limit: None });
    c.session.cancel();
    let counted = |e: &DbEvent| matches!(e, DbEvent::Counted { id: 7, .. });
    let ev = c.wait(counted, 15).await;
    assert!(matches!(ev, DbEvent::Counted { result: Err(DbError::Cancelled), .. }), "{ev:?}");
    c.session.send(DbCommand::Count { id: 7, sql, limit: None });
    let ev = c.wait(counted, 15).await;
    assert!(matches!(ev, DbEvent::Counted { result: Ok(0), .. }), "{ev:?}");
}

/// A cancel is for the last run sent: a run queued before it still runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_of_a_queued_run_leaves_the_run_before_it() {
    let test = "a_cancel_of_a_queued_run_leaves_the_run_before_it";
    let Some((_, admin)) = urls(test) else { return };
    let t = format!("shop.zz_it_cancelb_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS {t}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS {t}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE {t} (x int PRIMARY KEY)")).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::start(&admin, SessionRole::Query, false, test);
    c.session.send(execute(1, &format!("INSERT INTO {t} VALUES (1)")));
    c.session.send(execute(2, &format!("INSERT INTO {t} VALUES (2)")));
    c.session.cancel();
    let evs = c.answer(1).await;
    assert!(!matches!(evs.last().unwrap(), DbEvent::Failed { .. }), "the run before it: {evs:?}");
    let evs = c.answer(2).await;
    assert!(matches!(evs.last().unwrap(), DbEvent::Failed { cancelled: true, .. }), "{evs:?}");
    assert_eq!(xs(&admin, &t).await, [1]);
}

/// A count waiting behind a held result and cancelled there is the run cancelled, not the
/// statement sent after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_cancelled_behind_a_held_result_leaves_the_statement_after_it() {
    let test = "a_count_cancelled_behind_a_held_result";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "heldcancel", 700).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(1, "BEGIN").await;
    let evs = c.run(2, &[&format!("SELECT id FROM {} ORDER BY id", t.q())]).await;
    assert!(page_of(&evs).2, "a result held for more pages");
    c.session.send(DbCommand::Count { id: 3, sql: format!("SELECT count(*) FROM {}", t.q()), limit: None });
    c.session.cancel();
    c.session.send(execute(4, "SELECT 1"));
    let ev = c.wait(|e| matches!(e, DbEvent::Counted { id: 3, .. }), 15).await;
    assert!(matches!(ev, DbEvent::Counted { result: Err(DbError::Cancelled), .. }), "{ev:?}");
    let evs = c.answer(4).await;
    assert!(!matches!(evs.last().unwrap(), DbEvent::Failed { .. }), "the statement after it runs: {evs:?}");
    c.ok(5, "ROLLBACK").await;
}

/// A count waiting behind a held result is answered as soon as it is cancelled, without the
/// result being closed: its turn may never come while the result stays open.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_cancelled_behind_a_held_result_is_answered_at_once() {
    let test = "a_count_cancelled_behind_a_held_result_at_once";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "heldanswer", 700).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(1, "BEGIN").await;
    let evs = c.run(2, &[&format!("SELECT id FROM {} ORDER BY id", t.q())]).await;
    assert!(page_of(&evs).2, "a result held for more pages");
    c.session.send(DbCommand::Count { id: 3, sql: format!("SELECT count(*) FROM {}", t.q()), limit: None });
    tokio::time::sleep(Duration::from_millis(200)).await;
    c.session.cancel();
    let ev = c.wait(|e| matches!(e, DbEvent::Counted { id: 3, .. }), 5).await;
    assert!(matches!(ev, DbEvent::Counted { result: Err(DbError::Cancelled), .. }), "{ev:?}");
    c.session.send(DbCommand::FetchMore { id: 2 });
    match c.next(30).await {
        DbEvent::Page { id: 2, columns: None, rows, more: false, .. } => assert_eq!(rows.len(), 200),
        other => panic!("the result goes on: {other:?}"),
    }
    c.ok(4, "ROLLBACK").await;
}

/// A count waiting behind a held result after another count is answered as soon as it is
/// cancelled too, wherever it is in line, without the result being closed. The count before it
/// is not touched: it runs once the result ended. The one cancelled is answered once, and the
/// open transaction stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_cancelled_behind_another_behind_a_held_result_is_answered_at_once() {
    let test = "a_count_cancelled_behind_another_at_once";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "heldsecond", 700).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(1, "BEGIN").await;
    c.ok(2, &format!("DELETE FROM {} WHERE id = 1", t.q())).await;
    let evs = c.run(3, &[&format!("SELECT id FROM {} ORDER BY id", t.q())]).await;
    assert!(page_of(&evs).2, "a result held for more pages");
    let count = |id| DbCommand::Count { id, sql: format!("SELECT count(*) FROM {}", t.q()), limit: None };
    c.session.send(count(4));
    c.session.send(count(5));
    tokio::time::sleep(Duration::from_millis(200)).await;
    c.session.cancel();
    let ev = c.wait(|e| matches!(e, DbEvent::Counted { id: 4 | 5, .. }), 5).await;
    assert!(matches!(ev, DbEvent::Counted { id: 5, result: Err(DbError::Cancelled), .. }), "{ev:?}");
    c.session.send(DbCommand::FetchMore { id: 3 });
    match c.next(30).await {
        DbEvent::Page { id: 3, columns: None, rows, more: false, .. } => assert_eq!(rows.len(), 199),
        other => panic!("the result goes on: {other:?}"),
    }
    let ev = c.wait(|e| matches!(e, DbEvent::Counted { .. }), 15).await;
    assert!(matches!(ev, DbEvent::Counted { id: 4, result: Ok(699), .. }), "the count before it: {ev:?}");
    c.session.send(execute(6, &format!("SELECT count(*) FROM {}", t.q())));
    let evs = c.answer(6).await;
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Counted { .. })), "not answered again: {evs:?}");
    assert_eq!(page_of(&evs).1, &vec![vec![Some("699".to_string())]], "the transaction stays: {evs:?}");
    c.ok(7, "ROLLBACK").await;
}

/// Count with `sql` (run `id`) and time limit `limit`: its answer, and how long it took.
async fn count_within(c: &mut Conn, id: u64, sql: &str, limit: Option<Duration>) -> (Result<u64, DbError>, Duration) {
    let t0 = Instant::now();
    c.session.send(DbCommand::Count { id, sql: sql.to_string(), limit });
    match c.wait(|e| matches!(e, DbEvent::Counted { .. }), 30).await {
        DbEvent::Counted { result, .. } => (result, t0.elapsed()),
        other => panic!("{other:?}"),
    }
}

/// The planner's estimate of `sql` (run `id`), and how long it took.
async fn estimate(c: &mut Conn, id: u64, sql: &str) -> (Result<u64, DbError>, Duration) {
    let t0 = Instant::now();
    c.session.send(DbCommand::Estimate { id, sql: sql.to_string() });
    match c.wait(|e| matches!(e, DbEvent::Estimated { .. }), 30).await {
        DbEvent::Estimated { result, .. } => (result, t0.elapsed()),
        other => panic!("{other:?}"),
    }
}

/// A count with a time limit, behind a metadata lock another session holds (`LOCK TABLES …
/// WRITE`): the server stops it at the limit (`TimedOut`), or it gives up waiting for the lock
/// after 1 s (`LockTimeout`) when the limit is longer; a cancel is `Cancelled`; a session's own
/// shorter limit is kept. None of them is a number, and nothing of the limits stays on the session.
/// The estimate waits for the lock as long, and comes when the table is free.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_count_and_an_estimate_are_told_apart_when_stopped() {
    let test = "a_bounded_count_and_an_estimate_are_told_apart_when_stopped";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "bounded", 2000).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 100)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let limit = Some(Duration::from_secs(30));
    // A lock wait of the session's own, unlike the one any bounded statement asks for: exactly
    // this stays after each of them, however it ended.
    async fn lock_wait(c: &mut Conn, id: u64) -> Option<String> {
        let evs = c.run(id, &["SELECT @@SESSION.lock_wait_timeout"]).await;
        page_of(&evs).1[0][0].clone()
    }
    let own = Some("73".to_string());
    // MariaDB gives no estimate (refused at once), and limits a statement in seconds.
    let my = mariadb(&url).await;
    c.ok(20, "SET SESSION lock_wait_timeout = 73").await;
    assert_eq!(lock_wait(&mut c, 21).await, own);
    // Free: counted, and estimated within a factor of the rows.
    assert_eq!(count_within(&mut c, 1, &counted, limit).await.0, Ok(1900));
    assert_eq!(lock_wait(&mut c, 22).await, own, "after a count");
    let (est, _) = estimate(&mut c, 2, &rows).await;
    let est = est.expect("an estimate");
    assert!((190..=19_000).contains(&est), "{est}");
    assert_eq!(lock_wait(&mut c, 23).await, own, "after an estimate");
    // Held by another session.
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let (got, took) = count_within(&mut c, 3, &counted, Some(Duration::from_millis(400))).await;
    assert_eq!(got, Err(DbError::TimedOut(Duration::from_millis(400))), "{took:?}");
    assert!(took < Duration::from_secs(1), "stopped at the limit, before the lock wait's: {took:?}");
    assert_eq!(lock_wait(&mut c, 24).await, own, "after a time limit");
    let (got, took) = count_within(&mut c, 4, &counted, limit).await;
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(10), "{took:?}");
    assert_eq!(lock_wait(&mut c, 25).await, own, "after a count's lock wait");
    let (got, took) = estimate(&mut c, 5, &rows).await;
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(lock_wait(&mut c, 26).await, own, "after an estimate's lock wait");
    // The user's cancel (`KILL QUERY`) while it waits.
    c.session.send(DbCommand::Count { id: 6, sql: counted.clone(), limit });
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.session.cancel();
    let DbEvent::Counted { result, .. } = c.wait(|e| matches!(e, DbEvent::Counted { .. }), 30).await else {
        unreachable!()
    };
    assert_eq!(result, Err(DbError::Cancelled));
    assert_eq!(lock_wait(&mut c, 27).await, own, "after a cancel");
    // A shorter limit of the session's own stays.
    let (timeout, set, seen) =
        if my { ("max_statement_time", "0.7", "0.700000") } else { ("max_execution_time", "700", "700") };
    c.ok(7, &format!("SET SESSION {timeout} = {set}")).await;
    let (got, _) = count_within(&mut c, 8, &counted, limit).await;
    assert_eq!(got, Err(DbError::TimedOut(Duration::from_millis(700))));
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    // Nothing of the limits stays on the session.
    let evs = c.run(9, &[&format!("SELECT @@SESSION.{timeout}, @@SESSION.lock_wait_timeout")]).await;
    let (_, values, _) = page_of(&evs);
    assert_eq!(values[0][0].as_deref(), Some(seen), "the user's own");
    assert_eq!(values[0][1], own, "the user's own");
    c.ok(10, &format!("SET SESSION {timeout} = 0")).await;
    assert_eq!(count_within(&mut c, 11, &counted, limit).await.0, Ok(1900));
}

/// A bounded count and an estimate wait 1 s for a metadata lock another session holds, the
/// shortest wait the server takes, so never longer than the session's own (here
/// `lock_wait_timeout = 1`, which the allowlist's question cannot see: its own hint sets the
/// variable for itself), and the session's value stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_shorter_lock_wait_of_the_sessions_own_stays_a_bounded_reads_limit() {
    let test = "a_shorter_lock_wait_of_the_sessions_own_stays_a_bounded_reads_limit";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "lockwait_own", 50).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let limit = Some(Duration::from_secs(30));
    c.ok(1, "SET SESSION lock_wait_timeout = 1").await;
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let (got, took) = count_within(&mut c, 2, &counted, limit).await;
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_millis(1800), "the session's 1 s: {took:?}");
    let (got, took) = estimate(&mut c, 3, &rows).await;
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_millis(1800), "the session's 1 s: {took:?}");
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    let evs = c.run(4, &["SELECT @@SESSION.lock_wait_timeout"]).await;
    let (_, values, _) = page_of(&evs);
    assert_eq!(values[0][0].as_deref(), Some("1"), "the user's own stays");
    assert_eq!(count_within(&mut c, 5, &counted, limit).await.0, Ok(40));
}

/// The estimate is not asked with a transaction open (its metadata lock would stay until the
/// transaction ends), nor when the next transaction has settings of its own (it would use them
/// up); without autocommit it plans in a read-only transaction of its own that it ends.
#[tokio::test(flavor = "multi_thread")]
async fn an_estimate_waits_for_no_transaction_and_keeps_the_next_ones_settings() {
    use datarig_core::driver::Isolation;
    let test = "an_estimate_waits_for_no_transaction_and_keeps_the_next_ones_settings";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "estx", 50).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    c.ok(1, "START TRANSACTION").await;
    assert_eq!(estimate(&mut c, 2, &rows).await.0, Err(DbError::NotSupported));
    c.ok(3, "COMMIT").await;
    let evs = c.run(4, &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"]).await;
    assert_eq!(isolation_of(&evs), Some(None), "{evs:?}");
    assert_eq!(estimate(&mut c, 5, &rows).await.0, Err(DbError::NextTransactionSet));
    // A filtered table's count, with its time limit, is refused the same way.
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let refused = count_within(&mut c, 13, &counted, Some(Duration::from_secs(30))).await.0;
    assert_eq!(refused, Err(DbError::NextTransactionSet));
    c.ok(6, "START TRANSACTION").await;
    let evs = c.run(7, &["SELECT @@SESSION.transaction_isolation"]).await;
    assert!(!evs.is_empty());
    c.ok(8, "COMMIT").await;
    c.ok(9, "SET SESSION autocommit = 0").await;
    let est = estimate(&mut c, 10, &rows).await.0;
    assert!(est.is_ok());
    // Nothing stays open: a level set now is the session's at once.
    let evs = c.run(11, &["SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"]).await;
    assert_eq!(isolation_of(&evs), Some(Some(Isolation::ReadCommitted)), "{evs:?}");
    // A view is refused by the allowlist's question, as a count is.
    let view = "SELECT * FROM shop.order_summary WHERE (1 = 1)";
    let est = estimate(&mut c, 12, view).await.0;
    assert!(matches!(est, Err(DbError::NotRepeatable(_))), "{est:?}");
}

/// An estimate refused while a result is held is a run of the session all the same: a cancel of
/// the count sent after it reaches that count.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_an_estimate_refused_on_a_held_result_reaches_the_next_count() {
    let test = "a_cancel_after_an_estimate_refused_on_a_held_result";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "heldnum", 2000).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 100)", t.q());
    let evs = c.run_as(1, &[&rows], PagingMode::Hold).await;
    assert!(page_of(&evs).2, "more rows follow: the result is held");
    assert_eq!(estimate(&mut c, 2, &rows).await.0, Err(DbError::NotSupported));
    c.session.send(DbCommand::ClosePortal { id: 1 });
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    c.session.send(DbCommand::Count { id: 3, sql: counted, limit: Some(Duration::from_secs(30)) });
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.session.cancel();
    let DbEvent::Counted { result, .. } = c.wait(|e| matches!(e, DbEvent::Counted { .. }), 30).await else {
        unreachable!()
    };
    assert_eq!(result, Err(DbError::Cancelled), "the cancel reached the count, which would give up on the lock");
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
}

/// An estimate asked while a result is held is refused at once: queued behind the result it would
/// wait with its time limit not begun, and the tab with it. The result goes on paging.
#[tokio::test(flavor = "multi_thread")]
async fn an_estimate_is_refused_at_once_while_a_result_is_held() {
    let test = "an_estimate_is_refused_at_once_while_a_result_is_held";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "heldest", 2000).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 100)", t.q());
    let evs = c.run_as(1, &[&rows], PagingMode::Hold).await;
    assert!(page_of(&evs).2, "more rows follow: the result is held");
    let (got, took) = estimate(&mut c, 2, &rows).await;
    assert_eq!(got, Err(DbError::NotSupported));
    assert!(took < Duration::from_secs(2), "{took:?}");
    c.session.send(DbCommand::FetchMore { id: 1 });
    match c.next(30).await {
        DbEvent::Page { id: 1, columns: None, rows, .. } => assert!(!rows.is_empty()),
        other => panic!("{other:?}"),
    }
}

/// The row limit paging leaves on the session does not cap the planner's estimate; a `LIMIT` the
/// statement writes does.
#[tokio::test(flavor = "multi_thread")]
async fn an_estimate_is_not_capped_by_the_limit_paging_left() {
    let test = "an_estimate_is_not_capped_by_the_limit_paging_left";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "estpage", 2000).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 100)", t.q());
    let evs = c.run(1, &[&rows]).await;
    assert_eq!(page_of(&evs).1.len(), PAGE);
    let est = estimate(&mut c, 2, &rows).await.0.expect("an estimate");
    assert!(est > PAGE as u64 + 1, "{est}");
    let capped = format!("{rows} LIMIT 10");
    if mariadb(&url).await {
        // MariaDB's plan leaves the `LIMIT` out: no estimate, never the table read's rows.
        assert_eq!(estimate(&mut c, 3, &capped).await.0, Err(DbError::NoResult));
        not_on_mariadb(test, "a statement with a LIMIT has no estimate: its plan leaves the LIMIT out");
    } else {
        let est = estimate(&mut c, 3, &capped).await.0.expect("an estimate");
        assert!(est <= 10, "{est}");
    }
}

/// A dialer that keeps what its streams write and can hold back what the server answers on the
/// first one (the session's), as an answer slow to arrive. The streams after it (a cancel's) pass.
#[derive(Default)]
struct Tap {
    dialer: TcpDialer,
    state: Arc<TapState>,
}

#[derive(Default)]
struct TapState {
    written: std::sync::Mutex<String>,
    armed: std::sync::Mutex<Option<String>>,
    swap: std::sync::Mutex<Option<(String, String)>>,
    held: std::sync::atomic::AtomicBool,
    wakers: std::sync::Mutex<Vec<std::task::Waker>>,
}

impl TapState {
    /// Hold the answers from the next request whose bytes contain `text` on.
    fn hold_after(&self, text: &str) {
        *self.armed.lock().unwrap() = Some(text.to_string());
    }

    /// The next request whose bytes contain `from` goes to the server saying `to` instead, padded
    /// with blanks to the same length.
    fn swap(&self, from: &str, to: &str) {
        assert!(to.len() <= from.len());
        *self.swap.lock().unwrap() = Some((from.to_string(), format!("{to:<width$}", width = from.len())));
    }

    fn held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn release(&self) {
        self.held.store(false, std::sync::atomic::Ordering::SeqCst);
        for waker in self.wakers.lock().unwrap().drain(..) {
            waker.wake();
        }
    }

    fn written(&self) -> String {
        self.written.lock().unwrap().clone()
    }

    /// Forget what was written so far.
    fn clear(&self) {
        self.written.lock().unwrap().clear();
    }
}

struct Tapped {
    inner: datarig_core::transport::BoxedStream,
    state: Arc<TapState>,
    holds: bool,
}

impl tokio::io::AsyncRead for Tapped {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let me = self.get_mut();
        if me.holds && me.state.held() {
            me.state.wakers.lock().unwrap().push(cx.waker().clone());
            if me.state.held() {
                return std::task::Poll::Pending;
            }
        }
        std::pin::Pin::new(&mut me.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Tapped {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        let text = String::from_utf8_lossy(buf);
        if me.holds {
            let mut armed = me.state.armed.lock().unwrap();
            if armed.as_deref().is_some_and(|wanted| text.contains(wanted)) {
                *armed = None;
                me.state.held.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let swap = me.state.swap.lock().unwrap().clone().filter(|(from, _)| me.holds && text.contains(from.as_str()));
        let swapped = swap.as_ref().map(|(from, to)| {
            let at = buf.windows(from.len()).position(|w| w == from.as_bytes()).unwrap();
            [&buf[..at], to.as_bytes(), &buf[at + from.len()..]].concat()
        });
        let wrote = std::pin::Pin::new(&mut me.inner).poll_write(cx, swapped.as_deref().unwrap_or(buf));
        if matches!(wrote, std::task::Poll::Ready(Ok(_))) {
            me.state.written.lock().unwrap().push_str(&text);
            if swap.is_some() {
                *me.state.swap.lock().unwrap() = None;
            }
        }
        wrote
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl Dialer for Tap {
    fn dial(
        &self,
        host: &str,
        port: u16,
    ) -> futures::future::BoxFuture<
        'static,
        Result<datarig_core::transport::BoxedStream, datarig_core::transport::DialError>,
    > {
        let holds = self.dialer.dials.load(std::sync::atomic::Ordering::SeqCst) == 0;
        let (dial, state) = (self.dialer.dial(host, port), self.state.clone());
        Box::pin(async move {
            let inner = dial.await?;
            Ok(Box::new(Tapped { inner, state, holds }) as datarig_core::transport::BoxedStream)
        })
    }
}

/// A session of test `test` through a new [`Tap`]; `None` over TLS, whose bytes say nothing.
async fn tapped(url: &str, test: &str) -> Option<(Conn, Arc<TapState>)> {
    if std::env::var("DATARIG_TEST_MYSQL_SSLMODE").is_ok_and(|m| !m.eq_ignore_ascii_case("DISABLED")) {
        return None;
    }
    let tap = Arc::new(Tap::default());
    let state = tap.state.clone();
    let o = ConnectOptions::new(PAGE, SessionRole::Query, &tag(test)).dialer(Some(DialerRef(tap as Arc<dyn Dialer>)));
    Some((Conn::open_opts(url, SessionRole::Query, o).await, state))
}

/// Wait until `done`, at most 10 s.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// The answer of the count or the estimate the session runs.
async fn read_answer(c: &mut Conn) -> Result<u64, DbError> {
    let done = |e: &DbEvent| matches!(e, DbEvent::Counted { .. } | DbEvent::Estimated { .. });
    match c.wait(done, 30).await {
        DbEvent::Counted { result, .. } | DbEvent::Estimated { result, .. } => result,
        other => panic!("{other:?}"),
    }
}

/// A cancel that comes while a count or an estimate is being admitted finds nothing running at
/// the server, so it stops nothing there: the read is then not sent at all, and the run is
/// answered cancelled once. So too for one that comes while its own transaction is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_read_is_admitted_stops_it_unsent() {
    let test = "a_cancel_while_a_read_is_admitted_stops_it_unsent";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "admit", 50).await;
    let Some((mut c, tap)) = tapped(&url, test).await else { return };
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let limit = Some(Duration::from_secs(30));
    let count = |id| DbCommand::Count { id, sql: counted.clone(), limit };
    let plan = |id| DbCommand::Estimate { id, sql: rows.clone() };
    // (The kill's connection reads a `COUNT(*)` of its own first.)
    let not_sent = |written: &str| !written.contains("COUNT(*) FROM (") && !written.contains("EXPLAIN");

    // The catalog's answer held back until the kill for it was carried out.
    for (id, command) in [(1, count(1)), (2, plan(2))] {
        tap.clear();
        tap.hold_after("information_schema.TABLES");
        c.session.send(command);
        until("the question went out", || tap.held()).await;
        c.session.cancel();
        until("the kill went out", || tap.written().contains("KILL QUERY")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        tap.release();
        assert_eq!(read_answer(&mut c).await, Err(DbError::Cancelled), "{id}");
        assert!(not_sent(&tap.written()), "{id}: {}", tap.written());
        let evs = c.run(10 + id, &["SELECT 1"]).await;
        assert!(!evs.iter().any(|e| matches!(e, DbEvent::Counted { .. } | DbEvent::Estimated { .. })), "{evs:?}");
        assert_eq!(page_of(&evs).1, &vec![vec![Some("1".to_string())]]);
    }

    // Its own transaction opened meanwhile (without autocommit): ended again.
    c.ok(20, "SET SESSION autocommit = 0").await;
    for (id, command) in [(21, count(21)), (22, plan(22))] {
        tap.clear();
        tap.hold_after("START TRANSACTION READ ONLY");
        c.session.send(command);
        until("the transaction was opened", || tap.held()).await;
        c.session.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tap.release();
        assert_eq!(read_answer(&mut c).await, Err(DbError::Cancelled), "{id}");
        let written = tap.written();
        assert!(not_sent(&written), "{id}: {written}");
        assert!(written.contains("ROLLBACK"), "{id}: {written}");
    }
    c.session.send(count(23));
    assert_eq!(read_answer(&mut c).await, Ok(40), "the session goes on");
}

/// Someone else's interruption of the start of a read's own transaction is not the user's cancel,
/// also when the user cancels while the failed start is cleaned up after; one the user had asked
/// for when the answer came is. Nothing is read either way. The server answers the interruption
/// from a procedure that raises it, in the start's place: a real `KILL QUERY` cannot be timed to
/// land inside a statement this short.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_start_of_a_reads_transaction_is_cancelled_only_if_asked_by_then() {
    let test = "an_interrupted_start_of_a_reads_transaction_is_cancelled_only_if_asked_by_then";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "startkill", 50).await;
    let procedure = format!("zz_it_stop_{}", std::process::id());
    let _procedure = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{procedure}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{procedure}")).await.unwrap();
    a.query_drop(format!(
        "CREATE PROCEDURE shop.{procedure}() SIGNAL SQLSTATE '70100' SET MYSQL_ERRNO = 1317, \
         MESSAGE_TEXT = 'Query execution was interrupted'"
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    let Some((mut c, tap)) = tapped(&url, test).await else { return };
    c.ok(1, "SET SESSION autocommit = 0").await;
    let start = "START TRANSACTION READ ONLY";
    let call = format!("CALL {procedure}()");
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let count = |id| DbCommand::Count { id, sql: counted.clone(), limit: Some(Duration::from_secs(30)) };
    let plan = |id| DbCommand::Estimate { id, sql: rows.clone() };
    let not_read = |written: &str| !written.contains("COUNT(*)") && !written.contains("EXPLAIN");

    // Failed before the user cancelled: the cancel comes while the failed start is rolled back.
    for (id, command) in [(2, count(2)), (3, plan(3))] {
        tap.clear();
        tap.swap(start, &call);
        tap.hold_after("ROLLBACK");
        c.session.send(command);
        until("the failed start was cleaned up after", || tap.held()).await;
        c.session.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tap.release();
        let got = read_answer(&mut c).await;
        assert!(matches!(&got, Err(DbError::Server(m)) if m.text.contains("1317")), "{id}: {got:?}");
        assert!(not_read(&tap.written()), "{id}: {}", tap.written());
    }

    // The user cancelled while the answer was on its way.
    for (id, command) in [(4, count(4)), (5, plan(5))] {
        tap.clear();
        tap.swap(start, &call);
        tap.hold_after(start);
        c.session.send(command);
        until("the start went out", || tap.held()).await;
        c.session.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tap.release();
        assert_eq!(read_answer(&mut c).await, Err(DbError::Cancelled), "{id}");
        assert!(not_read(&tap.written()), "{id}: {}", tap.written());
    }
    c.session.send(count(6));
    assert_eq!(read_answer(&mut c).await, Ok(40), "the session goes on");
}

/// Someone else's `KILL QUERY` of a count or an estimate is not the user's cancel: the server's
/// words are the answer, also when the user cancels while the read is being cleaned up after.
#[tokio::test(flavor = "multi_thread")]
async fn someone_elses_kill_of_a_read_is_not_the_users_cancel() {
    let test = "someone_elses_kill_of_a_read_is_not_the_users_cancel";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "otherkill", 50).await;
    let Some((mut c, tap)) = tapped(&url, test).await else { return };
    let evs = c.run(1, &["SELECT CONNECTION_ID()"]).await;
    let session: u64 = page_of(&evs).1[0][0].as_deref().unwrap().parse().unwrap();
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let count = |id| DbCommand::Count { id, sql: counted.clone(), limit: Some(Duration::from_secs(30)) };
    let plan = |id| DbCommand::Estimate { id, sql: rows.clone() };
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let mut a = side(&admin).await;
    let waiting = format!(
        "SELECT COUNT(*) FROM performance_schema.threads WHERE PROCESSLIST_ID = {session} \
         AND PROCESSLIST_STATE LIKE '%metadata lock%'"
    );
    async fn kill_when_waiting(a: &mut mysql_async::Conn, waiting: &str, session: u64) {
        let deadline = Instant::now() + Duration::from_millis(900);
        while a.query_first::<u64, _>(waiting).await.unwrap() != Some(1) {
            assert!(Instant::now() < deadline, "the read never waited for the lock");
        }
        a.query_drop(format!("KILL QUERY {session}")).await.unwrap();
    }
    let from_the_server =
        |got: &Result<u64, DbError>| matches!(got, Err(DbError::Server(m)) if m.text.contains("1317"));

    for (id, command) in [(2, count(2)), (3, plan(3))] {
        c.session.send(command);
        kill_when_waiting(&mut a, &waiting, session).await;
        let got = read_answer(&mut c).await;
        assert!(from_the_server(&got), "{id}: {got:?}");
    }

    // Without autocommit the read ends its transaction after it: the user cancels meanwhile.
    c.ok(4, "SET SESSION autocommit = 0").await;
    for (id, command) in [(5, count(5)), (6, plan(6))] {
        tap.hold_after("ROLLBACK");
        c.session.send(command);
        kill_when_waiting(&mut a, &waiting, session).await;
        until("the read was cleaned up after", || tap.held()).await;
        c.session.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tap.release();
        let got = read_answer(&mut c).await;
        assert!(from_the_server(&got), "{id}: {got:?}");
    }
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    a.disconnect().await.unwrap();
}

// ── a count of a column's values ──────────────────────────────────────────

/// The app's group count of `column` (of type `type_name`, kind `kind`) of `shop.table`, under
/// filter text `other`, as `query::group_count` writes it.
fn group_sql(table: &str, column: &str, (type_name, kind): (&str, ValueKind), other: Option<&str>) -> String {
    use datarig_core::query::{ColumnFacts, ColumnKind, GroupCount, TableName, Target, group_count};
    let d = Dialect::MySql(MySqlMode::default());
    let t = TableName { database: None, schema: "shop".into(), name: table.into() };
    let target = Target::new(d, vec![ColumnFacts::new(column, ColumnKind::Other)]);
    let meta = datarig_core::driver::ColumnMeta::new(column.into(), type_name.into(), kind, None);
    let classifier = datarig_core::sql::risk::Classifier::new(Language::Sql(d));
    let g = GroupCount {
        table: &t,
        target: &target,
        column: &meta,
        enum_known: false,
        other,
        classifier: &classifier,
        read_only: false,
    };
    group_count(&g).expect("a group count")
}

/// Send `GroupCount` with `limit` as run `id`: its answer, whether it counted in the user's
/// transaction's snapshot, and how long it took.
async fn group_within(
    c: &mut Conn,
    id: u64,
    sql: &str,
    limit: Option<Duration>,
) -> (Result<datarig_core::driver::GroupCounts, DbError>, bool, Duration) {
    let t0 = Instant::now();
    c.session.send(DbCommand::GroupCount { id, sql: sql.to_string(), limit });
    match c.wait(|e| matches!(e, DbEvent::GroupCounted { .. }), 30).await {
        DbEvent::GroupCounted { id: got, result, snapshot } => {
            assert_eq!(got, id);
            (result, snapshot, t0.elapsed())
        }
        other => panic!("{other:?}"),
    }
}

/// The values and their rows of a group count, sorted.
fn group_pairs(g: &datarig_core::driver::GroupCounts) -> Vec<(Option<String>, u64)> {
    let mut out: Vec<(Option<String>, u64)> = g.values.iter().map(|v| (v.value.clone(), v.rows)).collect();
    out.sort();
    out
}

/// A group count with a time limit runs as a bounded count does, with the statement's own hints:
/// behind a metadata lock another session holds it is stopped at the limit (`TimedOut`) or gives
/// up waiting after 1 s (`LockTimeout`), the user's cancel is `Cancelled`, never a list; the
/// session's own limits stay as they were; inside the user's transaction it reads in its
/// snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_is_bounded_and_told_apart_when_stopped() {
    let test = "a_group_count_is_bounded_and_told_apart_when_stopped";
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "group", 2000).await;
    let mut a = side(&admin).await;
    a.query_drop(format!("ALTER TABLE {} ADD COLUMN k VARCHAR(10)", t.q())).await.unwrap();
    a.query_drop(format!("UPDATE {} SET k = CAST(id % 3 AS CHAR)", t.q())).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    mariadb(&url).await;
    let sql = group_sql(&t.name, "k", ("varchar", ValueKind::Text), Some("id > 100"));
    let limit = Some(Duration::from_secs(30));
    async fn limits(c: &mut Conn, id: u64) -> Vec<Cell> {
        // MariaDB's limit of a statement is `max_statement_time`.
        let timeout = if mariadb_cached() { "max_statement_time" } else { "max_execution_time" };
        let evs = c.run(id, &[&format!("SELECT @@SESSION.{timeout}, @@SESSION.lock_wait_timeout")]).await;
        page_of(&evs).1[0].clone()
    }
    c.ok(20, "SET SESSION lock_wait_timeout = 73").await;
    let own = limits(&mut c, 21).await;
    let want = vec![(Some("0".to_string()), 633), (Some("1".to_string()), 633), (Some("2".to_string()), 634)];
    let (got, snapshot, _) = group_within(&mut c, 1, &sql, limit).await;
    assert_eq!(got.as_ref().map(group_pairs), Ok(want.clone()));
    assert!(!snapshot);
    assert_eq!(limits(&mut c, 22).await, own, "after a group count");
    // Held by another session.
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let (got, _, took) = group_within(&mut c, 2, &sql, Some(Duration::from_millis(400))).await;
    assert_eq!(got, Err(DbError::TimedOut(Duration::from_millis(400))), "{took:?}");
    assert!(took < Duration::from_secs(1), "stopped at the limit, before the lock wait's: {took:?}");
    let (got, _, took) = group_within(&mut c, 3, &sql, limit).await;
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(10), "{took:?}");
    assert_eq!(limits(&mut c, 23).await, own, "after a lock wait");
    c.session.send(DbCommand::GroupCount { id: 4, sql: sql.clone(), limit });
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.session.cancel();
    let DbEvent::GroupCounted { result, .. } = c.wait(|e| matches!(e, DbEvent::GroupCounted { .. }), 30).await else {
        unreachable!()
    };
    assert_eq!(result, Err(DbError::Cancelled));
    assert_eq!(limits(&mut c, 24).await, own, "after a cancel");
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    // Inside the user's transaction (REPEATABLE READ): its snapshot.
    c.ok(5, "BEGIN").await;
    let (got, snapshot, _) = group_within(&mut c, 6, &sql, limit).await;
    assert_eq!(got.as_ref().map(group_pairs), Ok(want));
    assert!(snapshot, "the transaction's snapshot");
    c.ok(7, "ROLLBACK").await;
    // Text off the allowlist is never sent.
    let (got, _, _) = group_within(&mut c, 8, "SELECT SLEEP(5)", limit).await;
    assert!(matches!(got, Err(DbError::NotRepeatable(_))), "{got:?}");
}

/// A group count is refused unsent where it would lock the rows it reads (a transaction open at
/// `SERIALIZABLE` or a level not known) or use up the next transaction's settings; with no
/// transaction open it reads without a lock at any level: with autocommit on as a statement of
/// its own, with autocommit off in a `REPEATABLE READ` read-only transaction of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_refuses_locking_reads_and_the_next_transactions_settings() {
    let test = "a_group_count_refuses_locking_reads";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "grouplocks", 100).await;
    let mut a = side(&admin).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let id = only_session(&mut a, SessionRole::Query, test).await;
    let sql = group_sql(&t.name, "v", ("varchar", ValueKind::Text), Some("id <= 10"));
    let limit = Some(Duration::from_secs(30));
    c.ok(1, "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    // Autocommit on, no transaction: a read of its own, no lock.
    let (got, _, _) = group_within(&mut c, 2, &sql, limit).await;
    assert_eq!(got.map(|g| g.values.len()), Ok(10));
    assert_eq!(data_locks_of(&mut a, id, &t.name).await, 0, "no lock");
    // Autocommit off, no transaction open: read in a REPEATABLE READ read-only transaction of
    // its own, ended after it; no lock, the session's level and autocommit as they were.
    c.ok(3, "SET autocommit = 0").await;
    let (got, snapshot, _) = group_within(&mut c, 4, &sql, limit).await;
    assert_eq!((got.map(|g| g.values.len()), snapshot), (Ok(10), false));
    assert_eq!(data_locks_of(&mut a, id, &t.name).await, 0, "no lock");
    let probe = tx_names(&url, "SELECT CONCAT(@@SESSION.autocommit, ' ', @@SESSION.transaction_isolation)").await;
    let evs = c.run(40, &[&probe]).await;
    // MariaDB writes its switches as words.
    let off = if mariadb(&url).await { "OFF SERIALIZABLE" } else { "0 SERIALIZABLE" };
    assert_eq!(page_of(&evs).1[0][0].as_deref(), Some(off));
    c.ok(44, "COMMIT").await;
    // Autocommit off and a transaction open: refused, not asked.
    c.ok(41, "START TRANSACTION").await;
    assert_eq!(group_within(&mut c, 42, &sql, limit).await.0, Err(DbError::LockingRead));
    assert_eq!(data_locks_of(&mut a, id, &t.name).await, 0, "nothing was read");
    c.ok(43, "COMMIT").await;
    c.ok(5, "SET autocommit = 1").await;
    c.ok(6, "START TRANSACTION").await;
    assert_eq!(group_within(&mut c, 7, &sql, limit).await.0, Err(DbError::LockingRead));
    assert_eq!(data_locks_of(&mut a, id, &t.name).await, 0, "nothing was read");
    c.ok(8, "COMMIT").await;
    // At REPEATABLE READ inside a transaction: read in its snapshot.
    c.ok(9, "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ").await;
    c.ok(10, "START TRANSACTION").await;
    let (got, snapshot, _) = group_within(&mut c, 11, &sql, limit).await;
    assert_eq!((got.map(|g| g.values.len()), snapshot), (Ok(10), true));
    c.ok(12, "COMMIT").await;
    // A level for the next transaction only: refused, so as not to use it up.
    c.ok(13, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED").await;
    assert_eq!(group_within(&mut c, 14, &sql, limit).await.0, Err(DbError::NextTransactionSet));
    c.ok(15, "START TRANSACTION").await;
    c.ok(16, "COMMIT").await;
    let (got, _, _) = group_within(&mut c, 17, &sql, limit).await;
    assert_eq!(got.map(|g| g.values.len()), Ok(10));
    a.disconnect().await.unwrap();
}

/// A dialer whose streams count the bytes the client reads from the server.
#[derive(Default)]
struct CountingDialer {
    read: Arc<std::sync::atomic::AtomicUsize>,
}

/// A stream of [`CountingDialer`].
struct Counted {
    inner: tokio::net::TcpStream,
    read: Arc<std::sync::atomic::AtomicUsize>,
}

impl tokio::io::AsyncRead for Counted {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        self.read.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
        polled
    }
}

impl tokio::io::AsyncWrite for Counted {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Dialer for CountingDialer {
    fn dial(
        &self,
        host: &str,
        port: u16,
    ) -> futures::future::BoxFuture<
        'static,
        Result<datarig_core::transport::BoxedStream, datarig_core::transport::DialError>,
    > {
        let (host, read) = (host.to_string(), self.read.clone());
        Box::pin(async move {
            let inner = tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| datarig_core::transport::DialError::Failed(datarig_core::fault::Fault::io(&e)))?;
            Ok(Box::new(Counted { inner, read }) as datarig_core::transport::BoxedStream)
        })
    }
}

/// A group count receives only values of a bounded size, whatever the metadata it was written
/// from says: written for a number column that became `LONGTEXT` since (another session's
/// `ALTER TABLE`) with 2 MB of long values, it reads a few kilobytes (each value measured, the
/// long ones sent as their length alone), with autocommit and inside the user's transaction, and
/// the session goes on. An answer that comes without its values measured (a statement the app
/// does not write) is refused before a row of it is read: the connection is cut, so the rest is
/// never received, and the session is lost for why.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_receives_only_bounded_values_whatever_the_columns_type_was() {
    let test = "a_group_count_receives_only_bounded_values_whatever_the_columns_type_was";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(
        &admin,
        "groupbound",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, k INT)",
            "INSERT INTO {t} SELECT n, n % 3 FROM (WITH RECURSIVE s (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s \
             WHERE n < 30) SELECT n FROM s) AS g",
        ],
    )
    .await;
    let d = Arc::new(CountingDialer::default());
    let o =
        ConnectOptions::new(PAGE, SessionRole::Query, &tag(test)).dialer(Some(DialerRef(d.clone() as Arc<dyn Dialer>)));
    let mut c = Conn::open_opts(&url, SessionRole::Query, o).await;
    let received = || d.read.load(std::sync::atomic::Ordering::SeqCst);
    let stale = group_sql(&t.name, "k", ("int", ValueKind::Integer), None);
    let limit = Some(Duration::from_secs(30));
    let (got, _, _) = group_within(&mut c, 1, &stale, limit).await;
    assert_eq!(got.map(|g| g.values.len()), Ok(3), "counted while it is a number");
    let mut a = side(&admin).await;
    a.query_drop(format!("ALTER TABLE {} MODIFY k LONGTEXT", t.q())).await.unwrap();
    a.query_drop(format!("UPDATE {} SET k = CONCAT(REPEAT('x', 200000), id) WHERE id <= 10", t.q())).await.unwrap();
    for (id, in_tx) in [(2, false), (4, true)] {
        if in_tx {
            c.ok(3, "START TRANSACTION").await;
        }
        let before = received();
        let (got, _, _) = group_within(&mut c, id, &stale, if in_tx { None } else { limit }).await;
        let took = received() - before;
        let got = got.expect("counted");
        let long: Vec<_> = got.values.iter().filter(|v| !v.whole).collect();
        assert_eq!(long.len(), 10, "{id}");
        assert!(long.iter().all(|v| v.value.is_none() && v.bytes >= Some(200_001)));
        assert!(took < 64 * 1024, "{id}: {took} bytes received for 2 MB of values");
    }
    c.ok(5, "COMMIT").await;
    let evs = c.run(6, &["SELECT 1"]).await;
    assert_eq!(page_of(&evs).1[0][0].as_deref(), Some("1"), "the session goes on");
    // Not measured: refused at its columns, the rest never received.
    let unmeasured = format!("SELECT k, NULL, COUNT(*) FROM {} GROUP BY k ORDER BY COUNT(*) DESC LIMIT 201", t.q());
    let before = received();
    let (got, _, _) = group_within(&mut c, 7, &unmeasured, limit).await;
    assert_eq!(got, Err(DbError::SchemaChanged));
    c.wait(|e| matches!(e, DbEvent::Lost { .. }), 10).await;
    let took = received() - before;
    assert!(took < 1024 * 1024, "{took} bytes received of an answer of 2 MB");
    let mut again = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = again.run(1, &[&format!("SELECT COUNT(*) FROM {}", t.q())]).await;
    assert_eq!(page_of(&evs).1[0][0].as_deref(), Some("30"), "a new session reads");
    a.disconnect().await.unwrap();
}

/// The server groups strings and bytes by their first `max_sort_length` bytes: a group count
/// marks the values at least that long (the session's value as it is when it counts) as possibly
/// sharing a group, apart from whether they were sent whole; shorter ones, NULL and numbers are
/// not marked.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_marks_the_values_the_server_groups_by_a_prefix() {
    let test = "a_group_count_marks_the_values_the_server_groups_by_a_prefix";
    let Some((url, admin)) = urls(test) else { return };
    // The length the session lowers it to, and the values at least that long: MariaDB's least
    // is 64 bytes.
    let (lowered, t1, t2, b1, b2) = if mariadb(&admin).await {
        let a = "abcdef".repeat(11);
        let b = "01".repeat(64);
        (64, format!("{a}1"), format!("{a}2"), format!("{b}AA"), format!("{b}BB"))
    } else {
        (4, "abcdef1".to_string(), "abcdef2".to_string(), "01020304AA".to_string(), "01020304BB".to_string())
    };
    let t = Table::make(
        &admin,
        "groupprefix",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, t TEXT, b BLOB, v VARCHAR(3000), n INT)",
            &format!(
                "INSERT INTO {{t}} VALUES \
                 (1, 'ab', X'0102', 'ab', 123456), \
                 (2, '{t1}', X'{b1}', 'abcdef1', 123456), \
                 (3, '{t2}', X'{b2}', REPEAT('v', 2000), 7), \
                 (4, REPEAT('y', 2000), REPEAT(X'AB', 5000), NULL, NULL), \
                 (5, NULL, NULL, NULL, NULL)"
            ),
        ],
    )
    .await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    // (value, whole, prefix) of each value of `column`, sorted.
    async fn marks(c: &mut Conn, id: u64, sql: &str) -> Vec<(Option<String>, bool, bool)> {
        let (got, _, _) = group_within(c, id, sql, Some(Duration::from_secs(30))).await;
        let mut out: Vec<_> = got.expect("counted").values.into_iter().map(|v| (v.value, v.whole, v.prefix)).collect();
        out.sort();
        out
    }
    let text = group_sql(&t.name, "t", ("text", ValueKind::Text), None);
    let blob = group_sql(&t.name, "b", ("blob", ValueKind::Bytes), None);
    let varchar = group_sql(&t.name, "v", ("varchar", ValueKind::Text), None);
    let number = group_sql(&t.name, "n", ("int", ValueKind::Integer), None);
    let s = |v: &str| Some(v.to_string());
    let y = "y".repeat(2000);
    // The server's default (1024 bytes): the 2000-byte values, sent whole, are marked.
    assert_eq!(
        marks(&mut c, 1, &text).await,
        vec![
            (None, true, false),
            (s("ab"), true, false),
            (s(&t1), true, false),
            (s(&t2), true, false),
            (Some(y.clone()), true, true)
        ]
    );
    let v = "v".repeat(2000);
    assert_eq!(
        marks(&mut c, 2, &varchar).await,
        vec![(None, true, false), (s("ab"), true, false), (s("abcdef1"), true, false), (Some(v), true, true)]
    );
    // Lowered for the session: every value at least that long, sent or not.
    c.ok(3, &format!("SET SESSION max_sort_length = {lowered}")).await;
    assert_eq!(
        marks(&mut c, 4, &text).await,
        vec![
            (None, true, false),
            (s("ab"), true, false),
            (s(&t1), true, true),
            (s(&t2), true, true),
            (Some(y), true, true)
        ]
    );
    let got = marks(&mut c, 5, &blob).await;
    assert_eq!(got.iter().map(|(_, whole, prefix)| (*whole, *prefix)).collect::<Vec<_>>().len(), 5);
    assert_eq!(got.iter().filter(|(_, _, prefix)| *prefix).count(), 3, "{got:?}");
    assert!(got.iter().any(|(value, whole, prefix)| value.is_none() && !whole && *prefix), "the long one, not sent");
    // Numbers are not strings, whatever their length as text.
    assert!(marks(&mut c, 6, &number).await.iter().all(|(_, _, prefix)| !prefix));
    c.ok(7, "SET SESSION max_sort_length = DEFAULT").await;
    assert!(!marks(&mut c, 8, &text).await[3].2, "back to the default: abcdef2 is not marked");
}

/// Every value of a group count is the text a cell of it shows in the grid: `DECIMAL` with its
/// scale, `TIMESTAMP` in the session's time zone, `DATETIME`, binary data as hex, text, an
/// `ENUM`, `FLOAT`, integers signed and unsigned, `DATE`, `TIME` with fractions, `YEAR`,
/// `DOUBLE`, `TINYINT(1)`, and NULL (every value measured, whatever its type); a value over
/// 4 KiB comes as its length alone, not whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_decodes_values_as_the_grid_does() {
    let test = "a_group_count_decodes_values_as_the_grid_does";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(
        &admin,
        "groupvalues",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, n DECIMAL(10, 4), at TIMESTAMP(3) NULL, dt DATETIME NULL, \
             b VARBINARY(9000), t TEXT, e ENUM('a', 'b c'), f FLOAT, i INT, bi BIGINT UNSIGNED, d DATE, \
             tm TIME(2), y YEAR, dbl DOUBLE, bo TINYINT(1))",
            "INSERT INTO {t} VALUES \
             (1, 12.5, '2026-01-02 03:04:05.123', '2026-01-02 03:04:05', X'00FF10', 'x', 'a', 0.1, -7, \
              18446744073709551615, '2026-01-02', '-838:59:59.00', 2026, 0.1, 1), \
             (2, 12.5, '2026-01-02 03:04:05.123', '2026-01-02 03:04:05', X'00FF10', 'x', 'a', 0.1, -7, \
              18446744073709551615, '2026-01-02', '-838:59:59.00', 2026, 0.1, 1), \
             (3, -0.0001, '1999-12-31 23:59:59', '1000-01-01 00:00:00', X'', '', 'b c', -2.5, 0, 0, \
              '1000-01-01', '12:34:56.78', 1901, 1e300, 0), \
             (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
             (5, 7, '2026-06-01 00:00:00', '2026-06-01 00:00:00', REPEAT(X'AB', 5000), REPEAT('y', 5000), 'a', 3, \
              2147483647, 1, '9999-12-31', '00:00:00', 2155, -2.5, 1)",
        ],
    )
    .await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.ok(1, "SET time_zone = '+09:00'").await;
    let columns = [
        ("n", ("decimal", ValueKind::Decimal)),
        ("at", ("timestamp", ValueKind::TimestampTz)),
        ("dt", ("datetime", ValueKind::Timestamp)),
        ("b", ("varbinary", ValueKind::Bytes)),
        ("t", ("text", ValueKind::Text)),
        ("e", ("enum", ValueKind::Text)),
        ("f", ("float", ValueKind::Float)),
        ("i", ("int", ValueKind::Integer)),
        ("bi", ("bigint unsigned", ValueKind::Integer)),
        ("d", ("date", ValueKind::Date)),
        ("tm", ("time", ValueKind::Time)),
        ("y", ("year", ValueKind::Integer)),
        ("dbl", ("double", ValueKind::Float)),
        ("bo", ("tinyint", ValueKind::Integer)),
    ];
    let mut id = 10;
    for (column, ty) in columns {
        id += 1;
        let evs = c.run(id, &[&format!("SELECT {column} FROM {} ORDER BY id", t.q())]).await;
        let grid: Vec<Option<String>> = page_of(&evs).1.iter().map(|r| r[0].clone()).collect();
        id += 1;
        let (got, _, _) = group_within(&mut c, id, &group_sql(&t.name, column, ty, None), None).await;
        let got = got.unwrap_or_else(|e| panic!("{column}: {e:?}"));
        assert_eq!(got.values.iter().map(|v| v.rows).sum::<u64>(), 5, "{column}");
        for v in &got.values {
            if v.whole {
                let rows = grid.iter().filter(|g| **g == v.value).count() as u64;
                assert_eq!(rows, v.rows, "{column}: {:?} as the grid shows it", v.value);
            } else {
                assert_eq!((column, v.value.as_deref(), v.bytes, v.rows), (column, None, Some(5000), 1));
            }
        }
        let long = got.values.iter().filter(|v| !v.whole).count();
        assert_eq!(long, usize::from(matches!(column, "b" | "t")), "{column}");
        let null = got.values.iter().find(|v| v.value.is_none() && v.whole).expect("the NULL group");
        assert_eq!((null.bytes, null.rows), (None, 1), "{column}");
    }
}

/// A group count shows each value as the grid's cell of its column, also where the server writes
/// the column by its attributes: `YEAR` 0 as `0000`, `ZEROFILL` integers and decimals padded to
/// their width, `FLOAT(M,D)` and `DOUBLE(M,D)` with their decimals, `DATETIME` and `TIME` with
/// their fractional digits, `DECIMAL` with its scale, `TINYINT(1)`, `ENUM`, `SET` and binary
/// strings. A value whose text could not be told is never shown otherwise than the grid shows
/// it: it is taken back (not shown, `inexact`).
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_shows_values_as_their_columns_attributes_write_them() {
    let test = "a_group_count_shows_values_as_their_columns_attributes_write_them";
    let Some((url, admin)) = urls(test) else { return };
    let t = Table::make(
        &admin,
        "groupattrs",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, y YEAR, z INT(5) UNSIGNED ZEROFILL, \
             zb BIGINT(12) UNSIGNED ZEROFILL, zd DECIMAL(6, 2) UNSIGNED ZEROFILL, f FLOAT(7, 2), \
             d DOUBLE(10, 3), dt DATETIME(6), tm TIME(3), dc DECIMAL(10, 4), bo TINYINT(1), \
             e ENUM('a', 'bb'), st SET('x', 'y'), vb VARBINARY(10))",
            "INSERT INTO {t} VALUES \
             (1, 0, 42, 7, 1.5, 1.5, 1.5, '2026-01-02 03:04:05.1', '01:02:03.5', 1.5, 1, 'bb', 'x,y', X'00FF'), \
             (2, 0, 42, 7, 1.5, 1.5, 1.5, '2026-01-02 03:04:05.1', '01:02:03.5', 1.5, 1, 'bb', 'x,y', X'00FF'), \
             (3, 2026, 12345, 123456789012, 9999.99, -2.25, -0.001, '1000-01-01 00:00:00', '-838:59:59', -0.0001, 0, \
              'a', '', X''), \
             (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
             (5, 1901, 0, 0, 0, 0, 0, '9999-12-31 23:59:59.999999', '00:00:00', 0, -1, 'a', 'y', X'41')",
        ],
    )
    .await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let columns = [
        ("y", ("year", ValueKind::Integer)),
        ("z", ("int unsigned zerofill", ValueKind::Integer)),
        ("zb", ("bigint unsigned zerofill", ValueKind::Integer)),
        ("zd", ("decimal unsigned zerofill", ValueKind::Decimal)),
        ("f", ("float", ValueKind::Float)),
        ("d", ("double", ValueKind::Float)),
        ("dt", ("datetime", ValueKind::Timestamp)),
        ("tm", ("time", ValueKind::Time)),
        ("dc", ("decimal", ValueKind::Decimal)),
        ("bo", ("tinyint", ValueKind::Integer)),
        ("e", ("enum", ValueKind::Text)),
        ("st", ("set", ValueKind::Text)),
        ("vb", ("varbinary", ValueKind::Bytes)),
    ];
    let mut id = 10;
    for (column, ty) in columns {
        id += 1;
        let evs = c.run(id, &[&format!("SELECT {column} FROM {} ORDER BY id", t.q())]).await;
        let grid: Vec<Option<String>> = page_of(&evs).1.iter().map(|r| r[0].clone()).collect();
        id += 1;
        let (got, _, _) = group_within(&mut c, id, &group_sql(&t.name, column, ty, None), None).await;
        let got = got.unwrap_or_else(|e| panic!("{column}: {e:?}"));
        assert_eq!(got.values.iter().map(|v| v.rows).sum::<u64>(), 5, "{column}");
        for v in &got.values {
            assert!(!v.inexact, "{column}: {v:?} is told");
            let rows = grid.iter().filter(|g| **g == v.value).count() as u64;
            assert_eq!(rows, v.rows, "{column}: {:?} as the grid shows it ({grid:?})", v.value);
        }
    }
}

/// The table's columns come with its keys, in its order, with their types, `NOT NULL`, the
/// primary and foreign keys and the `INVISIBLE` ones.
#[tokio::test(flavor = "multi_thread")]
async fn the_keys_read_says_the_tables_columns() {
    let test = "the_keys_read_says_the_tables_columns";
    let Some((url, admin)) = urls(test) else { return };
    // The table that references it first.
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS shop.zz_it_colchild_{}", std::process::id())).await.unwrap();
    a.disconnect().await.unwrap();
    let parent = Table::make(&admin, "colparent", &["CREATE TABLE {t} (id BIGINT UNSIGNED PRIMARY KEY)"]).await;
    let child = Table::make(
        &admin,
        "colchild",
        &[&format!(
            "CREATE TABLE {{t}} (id INT NOT NULL, `Mixed Name` VARCHAR(20) NOT NULL, hidden INT NULL INVISIBLE, \
             parent_id BIGINT UNSIGNED NULL, amount DECIMAL(14, 2), PRIMARY KEY (id), \
             CONSTRAINT {{t}}_fk FOREIGN KEY (parent_id) REFERENCES {} (id))",
            parent.q()
        )
        .replace("{t}_fk", &format!("zz_it_colchild_fk_{}", std::process::id()))],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, "colread");
    m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await;
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: child.name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    assert_eq!(keys.primary_key, ["id"]);
    let got: Vec<(String, String, bool, bool, bool, bool)> = keys
        .columns
        .expect("the columns are known")
        .into_iter()
        .map(|c| (c.name, c.type_name, c.not_null, c.primary_key, c.foreign_key, c.invisible))
        .collect();
    let col = |n: &str, t: &str, nn, pk, fk, inv| (n.to_string(), t.to_string(), nn, pk, fk, inv);
    // MariaDB keeps an integer's display width in its type.
    let (int, bigint) =
        if mariadb(&url).await { ("int(11)", "bigint(20) unsigned") } else { ("int", "bigint unsigned") };
    assert_eq!(
        got,
        vec![
            col("id", int, true, true, false, false),
            col("Mixed Name", "varchar(20)", true, false, false, false),
            col("hidden", int, false, false, false, true),
            col("parent_id", bigint, false, false, true, false),
            col("amount", "decimal(14,2)", false, false, false, false),
        ]
    );
    drop(child);
    drop(parent);
}

/// A group count sent while a result is held waits behind it (nothing else is sent while it is
/// read) and runs once the result is closed; cancelled while it waits, it is answered at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_waits_behind_a_held_result() {
    let test = "a_group_count_waits_behind_a_held_result";
    let Some((url, admin)) = urls(test) else { return };
    let t = numbers(&admin, "groupheld", 700).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let sql = group_sql(&t.name, "v", ("varchar", ValueKind::Text), Some("id <= 3"));
    let evs = c.run_as(1, &[&format!("SELECT id FROM {} ORDER BY id", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2, "a result held for more pages");
    c.session.send(DbCommand::GroupCount { id: 2, sql: sql.clone(), limit: Some(Duration::from_secs(30)) });
    let early =
        tokio::time::timeout(Duration::from_millis(300), c.wait(|e| matches!(e, DbEvent::GroupCounted { .. }), 1))
            .await;
    assert!(early.is_err(), "not answered while the result is held");
    c.session.send(DbCommand::ClosePortal { id: 1 });
    let ev = c.wait(|e| matches!(e, DbEvent::GroupCounted { id: 2, .. }), 15).await;
    let DbEvent::GroupCounted { result: Ok(got), .. } = ev else { panic!("{ev:?}") };
    assert_eq!(
        group_pairs(&got),
        vec![(Some("row 1".into()), 1), (Some("row 2".into()), 1), (Some("row 3".into()), 1)]
    );
    // Cancelled while it waits: answered at once.
    let evs = c.run_as(3, &[&format!("SELECT id FROM {} ORDER BY id", t.q())], PagingMode::Hold).await;
    assert!(page_of(&evs).2);
    c.session.send(DbCommand::GroupCount { id: 4, sql, limit: None });
    tokio::time::sleep(Duration::from_millis(200)).await;
    c.session.cancel();
    let ev = c.wait(|e| matches!(e, DbEvent::GroupCounted { id: 4, .. }), 5).await;
    assert!(matches!(ev, DbEvent::GroupCounted { result: Err(DbError::Cancelled), .. }), "{ev:?}");
    c.session.send(DbCommand::ClosePortal { id: 3 });
    c.ok(5, "SELECT 1").await;
}

// ── MariaDB's own table shapes ─────────────────────────────────────────────

/// A test of a table shape MySQL does not have says so on stderr when the server is MySQL
/// (written to the real stderr handle, as the `SKIPPED` lines).
fn only_on_mariadb(test: &str) {
    let _ = writeln!(std::io::stderr(), "MYSQL {test}: MariaDB-only shape");
}

/// The statement the app reads a table tab of `shop.<name>` with, and its count of it.
fn table_read(name: &str, filter: Option<&str>) -> (String, String) {
    let sql = match filter {
        Some(f) => format!("SELECT * FROM `shop`.`{name}` WHERE {f}"),
        None => format!("SELECT * FROM `shop`.`{name}`"),
    };
    let count = format!("SELECT COUNT(*) FROM (\n{sql}\n) AS datarig_count");
    (sql, count)
}

/// The page run `id` reads past the first `skip` rows of `sql` (the next page of a table tab,
/// the statement run again).
async fn resumed(c: &mut Conn, id: u64, sql: &str, skip: u64) -> Vec<DbEvent> {
    c.session.send(DbCommand::Resume { max_rows: None, id, sql: sql.to_string(), skip, paging: PagingMode::NoHold });
    c.answer(id).await
}

/// The first cells of the rows of a page.
fn first_cells(rows: &[Vec<Cell>]) -> Vec<Option<String>> {
    rows.iter().map(|r| r[0].clone()).collect()
}

/// A MariaDB table whose generated and `AUTO_INCREMENT` columns are `INVISIBLE` (`EXTRA` then
/// says `VIRTUAL GENERATED, INVISIBLE`, `auto_increment, INVISIBLE`): the key metadata marks them
/// generated and auto-numbered, as for visible ones, and the table's order keys say which are
/// invisible.
#[tokio::test(flavor = "multi_thread")]
async fn an_invisible_generated_column_is_marked_in_keys_and_order_keys() {
    use datarig_core::driver::keys::Generated;
    let test = "an_invisible_generated_column_is_marked_in_keys_and_order_keys";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let t = Table::make(
        &admin,
        "invisible_generated",
        &["CREATE TABLE {t} (id INT AUTO_INCREMENT PRIMARY KEY INVISIBLE, a INT, \
           g INT AS (a + 1) VIRTUAL INVISIBLE, s INT AS (a + 2) STORED INVISIBLE)"],
    )
    .await;
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    match m.wait(|e| matches!(e, DbEvent::Keys(_)), 30).await {
        DbEvent::Keys(Ok(k)) => {
            let table = k.find(Some("shop"), &t.name).expect("the table");
            let generated: Vec<(&str, Generated)> =
                table.columns.values().map(|c| (c.name.as_str(), c.generated)).collect();
            assert_eq!(
                generated,
                [
                    ("id", Generated::AutoIncrement),
                    ("a", Generated::No),
                    ("g", Generated::Expression),
                    ("s", Generated::Expression),
                ],
                "invisible generated and auto-numbered columns are marked"
            );
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: t.name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    assert_eq!(keys.primary_key, ["id"]);
    let invisible: Vec<(String, bool)> =
        keys.columns.expect("the columns").into_iter().map(|c| (c.name, c.invisible)).collect();
    assert_eq!(invisible, [("id".into(), true), ("a".into(), false), ("g".into(), true), ("s".into(), true)]);
}

/// A MariaDB table with `INVISIBLE` columns (one plain with a default, one generated), as the
/// app reads it: the catalog and the database's listing have it as a table; the structure has
/// every column with its type, default and generation, and the keys read says which columns
/// are invisible; the server's DDL names them so and runs back into a copy that has them
/// invisible too. The table read (`SELECT *`, as a table tab sends it) shows the visible columns
/// only, as the server's own `SELECT *` does, and pages past the first page; its count is
/// exact; a filter on a visible column, and on an invisible one, reads the rows it names; the
/// rows copied as SQL run back into the copy (the invisible column, not shown, takes its
/// default there). The reads keep no metadata lock and no transaction open.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_invisible_columns_are_listed_read_and_copied() {
    use datarig_core::driver::ddl::DdlObject;
    use datarig_core::driver::structure::{ColumnFill, RelationKind};
    let test = "mariadb_invisible_columns_are_listed_read_and_copied";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let fill = "INSERT INTO {t} (id, c, v) WITH RECURSIVE d (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM d WHERE i < 99) \
         SELECT g.n, g.n + 1000, CONCAT('row ', g.n) FROM (SELECT a.i + b.i * 100 + 1 AS n FROM d a, d b) g \
         WHERE g.n <= 1200";
    let t = Table::make(
        &admin,
        "invisible",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, c INT INVISIBLE DEFAULT 7, v VARCHAR(40), \
             g INT AS (id * 2) VIRTUAL INVISIBLE)",
            fill,
        ],
    )
    .await;
    let copy = Table::make(&admin, "invisible_copy", &[]).await;
    let mut a = side(&admin).await;

    // The catalog and the listing.
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    match m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await {
        DbEvent::Catalog(Ok(cat)) => {
            let r = cat.relations.iter().find(|r| r.schema == "shop" && r.name == t.name).expect("the table");
            assert!(!r.is_view, "a table");
            let names: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["id", "c", "v", "g"], "every column, for completion");
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadObjects { schema: "shop".into() });
    match m.wait(|e| matches!(e, DbEvent::Objects { .. }), 15).await {
        DbEvent::Objects { result: Ok(o), .. } => {
            assert!(o.tables.contains(&t.name) && !o.views.contains(&t.name), "{o:?}");
            assert!(o.stats.contains_key(&t.name), "a table's estimates");
        }
        other => panic!("{other:?}"),
    }

    // The structure, and which columns are invisible.
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.kind, RelationKind::Table);
    let cols: Vec<(&str, &str, bool, Option<&str>, &ColumnFill)> = s
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.type_name.as_str(), c.not_null, c.default.as_deref(), &c.fill))
        .collect();
    assert_eq!(
        cols,
        [
            ("id", "int(11)", true, None, &ColumnFill::Default),
            ("c", "int(11)", false, Some("7"), &ColumnFill::Default),
            ("v", "varchar(40)", false, None, &ColumnFill::Default),
            ("g", "int(11)", false, None, &ColumnFill::Virtual("`id` * 2".into())),
        ],
        "an invisible generated column is generated"
    );
    m.session.send(DbCommand::LoadTableKeys { id: 1, schema: "shop".into(), table: t.name.clone() });
    let DbEvent::TableKeys { result, .. } = m.wait(|e| matches!(e, DbEvent::TableKeys { id: 1, .. }), 10).await else {
        unreachable!()
    };
    let keys = result.expect("the keys");
    assert_eq!(keys.primary_key, ["id"]);
    let invisible: Vec<(String, bool)> =
        keys.columns.expect("the columns").into_iter().map(|c| (c.name, c.invisible)).collect();
    assert_eq!(
        invisible,
        [("id".into(), false), ("c".into(), true), ("v".into(), false), ("g".into(), true)],
        "which columns `SELECT *` leaves out"
    );

    // The server's DDL, run back as the editor runs it into the copy.
    let (name, ddl) =
        verbatim(ddl_of(&mut m, DdlObject::Relation { schema: "shop".into(), name: t.name.clone() }).await);
    assert_eq!(name, t.q());
    assert!(ddl.contains("`c` int(11) INVISIBLE DEFAULT 7"), "{ddl}");
    assert!(ddl.contains("`g` int(11) GENERATED ALWAYS AS (`id` * 2) VIRTUAL INVISIBLE"), "{ddl}");
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut n = 0;
    replay(&mut q, &mut n, &ddl.replacen(&format!("`{}`", t.name), &format!("`{}`", copy.name), 1)).await;
    let extra: Vec<(String, String)> = a
        .exec(
            "SELECT COLUMN_NAME, EXTRA FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'shop' \
             AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (copy.name.as_str(),),
        )
        .await
        .unwrap();
    let hidden: Vec<&str> = extra.iter().filter(|(_, e)| e.contains("INVISIBLE")).map(|(c, _)| c.as_str()).collect();
    assert_eq!(hidden, ["c", "g"], "the copy's invisible columns: {extra:?}");

    // The table read: the visible columns, page by page.
    let qid = only_session(&mut a, SessionRole::Query, test).await;
    let (sql, count_sql) = table_read(&t.name, None);
    n += 1;
    let evs = q.run(n, &[&sql]).await;
    let (cols, rows, more) = page_of(&evs);
    assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"], "as `SELECT *` shows it");
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, true));
    assert_eq!(rows[0], [Some("1".to_string()), Some("row 1".to_string())]);
    assert_eq!(table_locks(&mut a, qid, &t.name).await, 0, "no metadata lock while the page is on screen");
    assert_eq!(open_transactions(&mut a, qid, 0).await, 0, "no transaction");
    n += 1;
    let evs = resumed(&mut q, n, &sql, PAGE as u64).await;
    let (cols, rows, more) = page_of(&evs);
    assert_eq!(cols.len(), 2);
    assert_eq!((first_cells(rows).first().cloned().flatten().as_deref(), rows.len(), more), (Some("501"), PAGE, true));
    n += 1;
    assert_eq!(count(&mut q, n, count_sql).await, (Ok(1200), false), "the exact count");

    // A filter on a visible column, and on an invisible one.
    for (filter, want) in [("v = 'row 7'", "7"), ("c = 1009", "9"), ("v LIKE 'row 11%' AND c > 1110", "111")] {
        let (sql, count_sql) = table_read(&t.name, Some(filter));
        n += 1;
        let evs = q.run(n, &[&sql]).await;
        let (_, rows, more) = page_of(&evs);
        assert!(!more, "{filter}");
        assert_eq!(first_cells(rows).first().cloned().flatten().as_deref(), Some(want), "{filter}");
        n += 1;
        assert_eq!(count(&mut q, n, count_sql).await.0, Ok(rows.len() as u64), "{filter}");
    }
    assert_eq!(table_locks(&mut a, qid, &t.name).await, 0, "no metadata lock after the reads");
    assert_eq!(open_transactions(&mut a, qid, 0).await, 0, "no transaction after the reads");
    let mid = only_session(&mut a, SessionRole::Meta, test).await;
    assert_eq!(metadata_locks_of(&mut a, mid).await, 0, "the metadata session keeps no lock");

    // The rows copied as SQL run back into the copy.
    a.query_drop(format!("DELETE FROM {} WHERE id > 3", t.q())).await.unwrap();
    let keys = keys_of(&mut m).await.unwrap();
    n += 1;
    let evs = q.run(n, &["SET SESSION time_zone = '+00:00'"]).await;
    let values = reported(&evs).0.expect("the session's values");
    n += 1;
    let insert =
        copied_as_sql(&mut q, n, &keys, &t, "*", MySqlMode::default(), &values, &MARIADB_OFFSETS, false).await.unwrap();
    assert!(!insert.contains("`c`") && !insert.contains("`g`"), "the columns shown: {insert}");
    let insert = insert.replace(&format!("`{}`", t.name), &format!("`{}`", copy.name));
    run_all(&mut q, 100, &insert, Dialect::MySql(MySqlMode::default())).await;
    let got: Vec<(i64, i64, String, i64)> =
        a.query(format!("SELECT id, c, v, g FROM {} ORDER BY id", copy.q())).await.unwrap();
    let want: Vec<(i64, i64, String, i64)> = (1..=3).map(|i| (i, 7, format!("row {i}"), i * 2)).collect();
    assert_eq!(got, want);
    a.disconnect().await.unwrap();
}

/// A MariaDB system-versioned table (`WITH SYSTEM VERSIONING`, `TABLE_TYPE` `SYSTEM VERSIONED`;
/// its row start and end are invisible, or columns of its own declared `INVISIBLE`) is a table
/// to the app: the catalog and the database's listing have it as a table, not a view; its
/// structure is a table's, the declared row start and end generated by the server; its DDL is
/// the server's and runs back into a copy that is versioned too. The table read pages past the
/// first page (the statement run again, as for any table), its count is exact and a filter
/// reads the rows it names; a user's `FOR SYSTEM_TIME ALL`, which reads the history too, runs
/// and pages. The reads keep no metadata lock and no transaction open.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_system_versioned_tables_are_listed_read_and_paged_as_tables() {
    use datarig_core::driver::ddl::DdlObject;
    use datarig_core::driver::structure::{ColumnFill, RelationKind};
    let test = "mariadb_system_versioned_tables_are_listed_read_and_paged_as_tables";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let fill = "INSERT INTO {t} (id, v) WITH RECURSIVE d (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM d WHERE i < 99) \
         SELECT g.n, CONCAT('row ', g.n) FROM (SELECT a.i + b.i * 100 + 1 AS n FROM d a, d b) g WHERE g.n <= 1200";
    // Ten rows changed: ten rows of history.
    let t = Table::make(
        &admin,
        "versioned",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, v VARCHAR(40)) WITH SYSTEM VERSIONING",
            fill,
            "UPDATE {t} SET v = CONCAT('new ', id) WHERE id <= 10",
        ],
    )
    .await;
    let declared = Table::make(
        &admin,
        "versioned_rows",
        &[
            "CREATE TABLE {t} (id INT PRIMARY KEY, v INT, \
             rs TIMESTAMP(6) GENERATED ALWAYS AS ROW START INVISIBLE, \
             re TIMESTAMP(6) GENERATED ALWAYS AS ROW END INVISIBLE, \
             PERIOD FOR SYSTEM_TIME (rs, re)) WITH SYSTEM VERSIONING",
            "INSERT INTO {t} (id, v) VALUES (1, 10), (2, 20)",
        ],
    )
    .await;
    let copy = Table::make(&admin, "versioned_copy", &[]).await;
    let mut a = side(&admin).await;
    let kind: Option<String> = a
        .exec_first(
            "SELECT TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'shop' AND TABLE_NAME = ?",
            (t.name.as_str(),),
        )
        .await
        .unwrap();
    assert_eq!(kind.as_deref(), Some("SYSTEM VERSIONED"), "the shape under test");

    // The catalog and the listing: tables, not views.
    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    match m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await {
        DbEvent::Catalog(Ok(cat)) => {
            for (name, columns) in [(&t.name, &["id", "v"][..]), (&declared.name, &["id", "v", "rs", "re"][..])] {
                let r = cat.relations.iter().find(|r| r.schema == "shop" && &r.name == name).expect("the table");
                assert!(!r.is_view, "{name} is a table, not a view");
                assert_eq!(r.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), columns);
            }
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadObjects { schema: "shop".into() });
    match m.wait(|e| matches!(e, DbEvent::Objects { .. }), 15).await {
        DbEvent::Objects { result: Ok(o), .. } => {
            for name in [&t.name, &declared.name] {
                assert!(o.tables.contains(name), "{name} listed with the tables: {o:?}");
                assert!(!o.views.contains(name), "{name} not listed with the views: {o:?}");
                assert!(o.stats.contains_key(name), "{name}: a table's estimates");
            }
        }
        other => panic!("{other:?}"),
    }

    // The structure.
    let s = structure_of(&mut m, &t.name).await.unwrap();
    assert_eq!(s.kind, RelationKind::Table);
    assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    let s = structure_of(&mut m, &declared.name).await.unwrap();
    assert_eq!(s.kind, RelationKind::Table);
    let fills: Vec<(&str, &ColumnFill)> = s.columns.iter().map(|c| (c.name.as_str(), &c.fill)).collect();
    assert_eq!(
        fills,
        [
            ("id", &ColumnFill::Default),
            ("v", &ColumnFill::Default),
            ("rs", &ColumnFill::Stored("ROW START".into())),
            ("re", &ColumnFill::Stored("ROW END".into())),
        ],
        "the row start and end are the server's to fill"
    );

    // The server's DDL, run back into the copy, which is versioned too.
    let (name, ddl) =
        verbatim(ddl_of(&mut m, DdlObject::Relation { schema: "shop".into(), name: t.name.clone() }).await);
    assert_eq!(name, t.q());
    assert!(ddl.contains(" WITH SYSTEM VERSIONING"), "{ddl}");
    let (_, rows_ddl) =
        verbatim(ddl_of(&mut m, DdlObject::Relation { schema: "shop".into(), name: declared.name.clone() }).await);
    assert!(rows_ddl.contains("PERIOD FOR SYSTEM_TIME (`rs`, `re`)"), "{rows_ddl}");
    let mut q = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut n = 0;
    replay(&mut q, &mut n, &ddl.replacen(&format!("`{}`", t.name), &format!("`{}`", copy.name), 1)).await;
    let kind: Option<String> = a
        .exec_first(
            "SELECT TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'shop' AND TABLE_NAME = ?",
            (copy.name.as_str(),),
        )
        .await
        .unwrap();
    assert_eq!(kind.as_deref(), Some("SYSTEM VERSIONED"), "the copy is versioned");

    // The table read, page by page; its count; a filter.
    let qid = only_session(&mut a, SessionRole::Query, test).await;
    let (sql, count_sql) = table_read(&t.name, None);
    n += 1;
    let evs = q.run(n, &[&sql]).await;
    let (cols, rows, more) = page_of(&evs);
    assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"]);
    assert_eq!((rows.len(), more, released(&evs)), (PAGE, true, true));
    assert_eq!(table_locks(&mut a, qid, &t.name).await, 0, "no metadata lock while the page is on screen");
    assert_eq!(open_transactions(&mut a, qid, 0).await, 0, "no transaction");
    n += 1;
    let evs = resumed(&mut q, n, &sql, PAGE as u64).await;
    match evs.last() {
        Some(DbEvent::Page { columns: Some(_), rows, more, .. }) => {
            assert_eq!((rows.len(), *more), (PAGE, true), "the next page of a table");
        }
        other => panic!("the next page of a system-versioned table: {other:?}"),
    }
    n += 1;
    assert_eq!(count(&mut q, n, count_sql).await, (Ok(1200), false), "the exact count of a table");
    let (filtered, filtered_count) = table_read(&t.name, Some("v = 'new 3' OR v = 'row 11'"));
    n += 1;
    let evs = q.run(n, &[&filtered]).await;
    let (_, rows, more) = page_of(&evs);
    let mut ids = first_cells(rows);
    ids.sort();
    assert_eq!((ids, more), (vec![Some("11".to_string()), Some("3".to_string())], false));
    n += 1;
    assert_eq!(count(&mut q, n, filtered_count).await.0, Ok(2), "the filter's count");

    // A user's read of the history: the current rows and the ten changed ones, page by page.
    let all = format!("SELECT id, v FROM {} FOR SYSTEM_TIME ALL ORDER BY id, v", t.q());
    n += 1;
    let evs = q.run(n, &[&all]).await;
    let (_, rows, more) = page_of(&evs);
    assert_eq!((rows.len(), more), (PAGE, true));
    assert_eq!(rows[0], [Some("1".to_string()), Some("new 1".to_string())]);
    assert_eq!(rows[1], [Some("1".to_string()), Some("row 1".to_string())], "the history too");
    n += 1;
    let evs = resumed(&mut q, n, &all, 1000).await;
    match evs.last() {
        Some(DbEvent::Page { columns: Some(_), rows, more, .. }) => {
            assert_eq!((rows.len(), *more), (210, false), "the last page of the history");
        }
        other => panic!("the next page of a FOR SYSTEM_TIME ALL read: {other:?}"),
    }

    // The rows of the table with a declared row start and end, copied as SQL, run back into a
    // copy made from its DDL: the server fills the row start and end there.
    let rows_copy = Table::make(&admin, "versioned_rows_copy", &[]).await;
    replay(&mut q, &mut n, &rows_ddl.replacen(&format!("`{}`", declared.name), &format!("`{}`", rows_copy.name), 1))
        .await;
    let keys = keys_of(&mut m).await.unwrap();
    n += 1;
    let evs = q.run(n, &["SET SESSION time_zone = '+00:00'"]).await;
    let values = reported(&evs).0.expect("the session's values");
    n += 1;
    let insert =
        copied_as_sql(&mut q, n, &keys, &declared, "*", MySqlMode::default(), &values, &MARIADB_OFFSETS, false)
            .await
            .unwrap();
    assert!(!insert.contains("`rs`") && !insert.contains("`re`"), "the columns shown: {insert}");
    let insert = insert.replace(&format!("`{}`", declared.name), &format!("`{}`", rows_copy.name));
    run_all(&mut q, 100, &insert, Dialect::MySql(MySqlMode::default())).await;
    let got: Vec<(i64, i64)> = a.query(format!("SELECT id, v FROM {} ORDER BY id", rows_copy.q())).await.unwrap();
    assert_eq!(got, [(1, 10), (2, 20)]);
    assert_eq!(table_locks(&mut a, qid, &t.name).await, 0, "no metadata lock after the reads");
    assert_eq!(open_transactions(&mut a, qid, 0).await, 0, "no transaction after the reads");
    let mid = only_session(&mut a, SessionRole::Meta, test).await;
    assert_eq!(metadata_locks_of(&mut a, mid).await, 0, "the metadata session keeps no lock");
    a.disconnect().await.unwrap();
}

/// A MariaDB sequence (`CREATE SEQUENCE`, `TABLE_TYPE` `SEQUENCE`) is a table to the app, as its
/// DDL already is (`SHOW CREATE TABLE`): the catalog and the database's listing have it with the
/// tables and its estimates, never with the views; its DDL is the server's.
#[tokio::test(flavor = "multi_thread")]
async fn a_sequence_is_listed_with_tables() {
    use datarig_core::driver::ddl::DdlObject;
    let test = "a_sequence_is_listed_with_tables";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let s = Table::make(&admin, "sequence", &["CREATE SEQUENCE {t} START WITH 5"]).await;
    let mut a = side(&admin).await;
    let kind: Option<String> = a
        .exec_first(
            "SELECT TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'shop' AND TABLE_NAME = ?",
            (s.name.as_str(),),
        )
        .await
        .unwrap();
    assert_eq!(kind.as_deref(), Some("SEQUENCE"), "the shape under test");
    a.disconnect().await.unwrap();

    let mut m = Conn::start(&url, SessionRole::Meta, false, test);
    match m.wait(|e| matches!(e, DbEvent::Catalog(_)), 30).await {
        DbEvent::Catalog(Ok(cat)) => {
            let r = cat.relations.iter().find(|r| r.schema == "shop" && r.name == s.name).expect("the sequence");
            assert!(!r.is_view, "{} is a table, not a view", s.name);
        }
        other => panic!("{other:?}"),
    }
    m.session.send(DbCommand::LoadObjects { schema: "shop".into() });
    match m.wait(|e| matches!(e, DbEvent::Objects { .. }), 15).await {
        DbEvent::Objects { result: Ok(o), .. } => {
            assert!(o.tables.contains(&s.name), "listed with the tables: {o:?}");
            assert!(!o.views.contains(&s.name), "not listed with the views: {o:?}");
            assert!(o.stats.contains_key(&s.name), "a table's estimates");
        }
        other => panic!("{other:?}"),
    }
    // Its structure is not read, as before: a sequence's columns are the server's.
    assert_eq!(structure_of(&mut m, &s.name).await.err(), Some(DbError::NotSupported));
    let (name, ddl) =
        verbatim(ddl_of(&mut m, DdlObject::Relation { schema: "shop".into(), name: s.name.clone() }).await);
    assert_eq!(name, s.q());
    // The server's `SHOW CREATE TABLE`: the sequence as a table that says it is one.
    assert!(ddl.starts_with("CREATE TABLE ") && ddl.contains(" SEQUENCE=1"), "{ddl}");
}

/// The paging limit (`sql_select_limit` at a page and one row more) cuts what a top-level
/// `SELECT` does row by row, not only what it shows: a last statement that calls a stored
/// function runs without it, so the function runs for every row (here one that writes a row of
/// a log for each), and its result is read to its end; a plain read is still cut at a page.
/// `SELECT … INTO @v` keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn a_select_that_runs_code_is_never_cut_at_a_page() {
    let Some((url, admin)) = urls("a_select_that_runs_code_is_never_cut_at_a_page") else { return };
    let t = numbers(&admin, "fnpage", 600).await;
    let log = Table::make(&admin, "fnpagelog", &["CREATE TABLE {t} (id INT AUTO_INCREMENT PRIMARY KEY)"]).await;
    let f = format!("zz_it_fnpage_{}", std::process::id());
    let _f = Cleanup { url: admin.clone(), sql: format!("DROP FUNCTION IF EXISTS shop.{f}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP FUNCTION IF EXISTS shop.{f}")).await.unwrap();
    a.query_drop(format!(
        "CREATE FUNCTION shop.{f}(x INT) RETURNS INT DETERMINISTIC MODIFIES SQL DATA \
         BEGIN INSERT INTO {} () VALUES (); RETURN x; END",
        log.q()
    ))
    .await
    .unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, "fnpage").await;
    // A plain read: a page, and more follow.
    let evs = c.run(1, &[&format!("SELECT id FROM {}", t.q())]).await;
    assert_eq!((page_of(&evs).1.len(), page_of(&evs).2), (PAGE, true));
    // A call of a stored function: every row is read, page by page, to its end.
    c.session.send(DbCommand::Execute {
        id: 2,
        statements: vec![format!("SELECT shop.{f}(id) FROM {}", t.q())],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let mut rows = 0;
    loop {
        match c.next(30).await {
            DbEvent::Page { id: 2, rows: r, more, .. } => {
                rows += r.len();
                if !more {
                    break;
                }
                c.session.send(DbCommand::FetchMore { id: 2 });
            }
            DbEvent::Failed { id: 2, error, .. } => panic!("{error:?}"),
            _ => {}
        }
    }
    assert_eq!(rows, 600, "every row came");
    assert_eq!(rows_in(&mut c, 3, &log.q()).await, "600", "the function ran for every row");
    // Variables set from a query: the limit does not apply either.
    c.ok(4, &format!("SELECT MAX(id) INTO @zz_max FROM {}", t.q())).await;
    let evs = c.run(5, &["SELECT @zz_max"]).await;
    assert_eq!(page_of(&evs).1[0][0].as_deref(), Some("600"));
}

/// What a [`Misreport`] stream looks for in the server's answers: the session's read-only as its
/// session state tracking reports it (`ON`, by either name), and what it puts there instead
/// (`NO`, the same length, which no server writes for on).
const REPORTED: [(&[u8], &[u8]); 2] = [
    (b"\x15transaction_read_only\x02ON", b"\x15transaction_read_only\x02NO"),
    (b"\x0ctx_read_only\x02ON", b"\x0ctx_read_only\x02NO"),
];

/// What an [`unkept`](MisreportDialer::unkept) stream looks for in what the client sends: the
/// set-up's read-only (by either name), and what it sends instead (off, the same length, so the
/// packet's header stays right).
const UNKEPT: [(&[u8], &[u8]); 2] =
    [(b"transaction_read_only = ON", b"transaction_read_only = 0 "), (b"tx_read_only = ON", b"tx_read_only = 0 ")];

/// A dialer whose streams change every read-only the server reports as on into a value that is
/// not on, as a server (or something in front of it) that reports it otherwise would. It counts
/// what it changed.
#[derive(Default)]
struct MisreportDialer {
    dialer: TcpDialer,
    changed: Arc<std::sync::atomic::AtomicUsize>,
    /// Its streams also change the set-up's read-only to off before the server gets it ([`UNKEPT`]),
    /// as a server that takes the setting but does not keep it would leave the session.
    unkept: bool,
}

/// A stream that hands the server's answers on in whole packets (however the reads split them),
/// each changed as [`REPORTED`] says.
struct Misreport {
    inner: datarig_core::transport::BoxedStream,
    changed: Arc<std::sync::atomic::AtomicUsize>,
    /// Read, not yet a whole packet.
    pending: Vec<u8>,
    /// Whole packets, changed, not yet handed on.
    ready: std::collections::VecDeque<u8>,
    /// What the client sends is changed as [`UNKEPT`] says.
    unkept: bool,
    /// Taken from the client and changed, not yet written to the server.
    out: Vec<u8>,
    /// The changes in `out`, counted in `changed` once all of it is written.
    out_changes: usize,
}

impl Misreport {
    /// Write all of `out` to the server; its changes count once it is all written.
    fn drain(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        while !self.out.is_empty() {
            match std::task::ready!(tokio::io::AsyncWrite::poll_write(
                std::pin::Pin::new(&mut self.inner),
                cx,
                &self.out
            )) {
                Ok(0) => return std::task::Poll::Ready(Err(std::io::ErrorKind::WriteZero.into())),
                Ok(n) => drop(self.out.drain(..n)),
                Err(e) => return std::task::Poll::Ready(Err(e)),
            }
        }
        self.changed.fetch_add(std::mem::take(&mut self.out_changes), std::sync::atomic::Ordering::SeqCst);
        std::task::Poll::Ready(Ok(()))
    }

    /// Move every whole packet of `pending` to `ready`, changed.
    fn packets(&mut self) {
        loop {
            if self.pending.len() < 4 {
                return;
            }
            let len = 4
                + usize::from(self.pending[0])
                + (usize::from(self.pending[1]) << 8)
                + (usize::from(self.pending[2]) << 16);
            if self.pending.len() < len {
                return;
            }
            let mut packet: Vec<u8> = self.pending.drain(..len).collect();
            for (from, to) in REPORTED {
                let mut at = 0;
                while let Some(i) = packet[at..].windows(from.len()).position(|w| w == from) {
                    let i = at + i;
                    packet[i..i + from.len()].copy_from_slice(to);
                    self.changed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    at = i + from.len();
                }
            }
            self.ready.extend(packet);
        }
    }
}

impl tokio::io::AsyncRead for Misreport {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let me = self.get_mut();
        while me.ready.is_empty() {
            let mut chunk = [0u8; 4096];
            let mut read = tokio::io::ReadBuf::new(&mut chunk);
            match std::pin::Pin::new(&mut me.inner).poll_read(cx, &mut read) {
                std::task::Poll::Ready(Ok(())) if read.filled().is_empty() => {
                    // The end: whatever is left is handed on as it is.
                    me.ready.extend(me.pending.drain(..));
                    break;
                }
                std::task::Poll::Ready(Ok(())) => {
                    me.pending.extend_from_slice(read.filled());
                    me.packets();
                }
                other => return other,
            }
        }
        let n = buf.remaining().min(me.ready.len());
        let out: Vec<u8> = me.ready.drain(..n).collect();
        buf.put_slice(&out);
        std::task::Poll::Ready(Ok(()))
    }
}

impl tokio::io::AsyncWrite for Misreport {
    /// Unchanged without [`unkept`](Misreport::unkept); with it, `buf` is taken whole into
    /// [`out`](Misreport::out), changed, once what was taken before has gone to the server.
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        if !me.unkept {
            return std::pin::Pin::new(&mut me.inner).poll_write(cx, buf);
        }
        std::task::ready!(me.drain(cx))?;
        let start = me.out.len();
        me.out.extend_from_slice(buf);
        for (from, to) in UNKEPT {
            let mut at = start;
            while let Some(i) = me.out[at..].windows(from.len()).position(|w| w == from) {
                let i = at + i;
                me.out[i..i + from.len()].copy_from_slice(to);
                me.out_changes += 1;
                at = i + from.len();
            }
        }
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let me = self.get_mut();
        std::task::ready!(me.drain(cx))?;
        std::pin::Pin::new(&mut me.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let me = self.get_mut();
        std::task::ready!(me.drain(cx))?;
        std::pin::Pin::new(&mut me.inner).poll_shutdown(cx)
    }
}

impl Dialer for MisreportDialer {
    fn dial(
        &self,
        host: &str,
        port: u16,
    ) -> futures::future::BoxFuture<
        'static,
        Result<datarig_core::transport::BoxedStream, datarig_core::transport::DialError>,
    > {
        let (dial, changed, unkept) = (self.dialer.dial(host, port), self.changed.clone(), self.unkept);
        Box::pin(async move {
            let inner = dial.await?;
            let (pending, ready) = (Vec::new(), std::collections::VecDeque::new());
            Ok(Box::new(Misreport { inner, changed, pending, ready, unkept, out: Vec::new(), out_changes: 0 })
                as datarig_core::transport::BoxedStream)
        })
    }
}

/// A session that must be read-only, whose server reports its read-only as something other
/// than on, is asked: it opens when the server answers that it is read-only (the metadata and
/// monitor sessions, and a read-only profile's query session), instead of being refused on
/// the report alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_reported_otherwise_is_asked_before_it_is_refused() {
    let test = "a_read_only_session_reported_otherwise_is_asked";
    let Some(url) = my_url(test) else { return };
    // Over TLS the bytes say nothing.
    if std::env::var("DATARIG_TEST_MYSQL_SSLMODE").is_ok_and(|m| !m.eq_ignore_ascii_case("DISABLED")) {
        return;
    }
    for (role, read_only) in [(SessionRole::Meta, false), (SessionRole::Monitor, false), (SessionRole::Query, true)] {
        let d = Arc::new(MisreportDialer::default());
        let changed = d.changed.clone();
        let o = ConnectOptions::new(PAGE, role, &tag(test))
            .read_only(read_only)
            .dialer(Some(DialerRef(d as Arc<dyn Dialer>)));
        let (tx, mut rx) = unbounded_channel();
        let session = MyDriver.connect(&profile(&url), role, o, tx);
        let opened = loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
                Some(DbEvent::Connected) => break Ok(()),
                Some(DbEvent::ConnectFailed { error, .. }) => break Err(error),
                Some(_) => {}
                None => panic!("closed"),
            }
        };
        assert!(changed.load(std::sync::atomic::Ordering::SeqCst) > 0, "{role:?}: the report was not changed");
        assert_eq!(opened, Ok(()), "{role:?}");
        drop(session);
    }
}

/// A read-only profile's session whose start-up statement turns its read-only off is refused,
/// and the refusal says what the server reported and answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_left_writable_is_refused_with_the_servers_values() {
    let test = "a_session_left_writable_is_refused_with_the_servers_values";
    let Some((url, admin)) = urls(test) else { return };
    let mut admin = side(&admin).await;
    let mariadb = is_mariadb(&mut admin).await;
    let refused = starting(&url, SessionRole::Query, test, true, &["SET SESSION TRANSACTION READ WRITE"]).await.err();
    let Some(DbError::Connection(fault)) = &refused else { panic!("{refused:?}") };
    let text = fault.to_string();
    assert!(text.starts_with("the server did not make the session read-only (reported "), "{text}");
    assert!(text.contains("_read_only: OFF; asked: "), "{text}");
    // As the server writes them: MySQL `0`, MariaDB `OFF`.
    let off = if mariadb { "OFF" } else { "0" };
    assert!(text.contains(&format!("_read_only {off}, ")), "{text}");
    assert!(text.ends_with(&format!("innodb_read_only {off})")), "{text}");
    assert_eq!(text.contains("super_read_only 0"), !mariadb, "{text}");
}

/// A session that must be read-only, whose server does not keep the setting (it reads back
/// off): the metadata and monitor sessions open anyway and say what the server reported and
/// answered, as they send only the app's own fixed reads; a read-only profile's query session
/// is still refused, with the same values.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_the_server_does_not_keep_is_said_by_metadata_and_monitor_and_refused_to_queries() {
    let test = "a_read_only_the_server_does_not_keep";
    let Some((url, admin)) = urls(test) else { return };
    // Over TLS the bytes cannot be changed.
    if std::env::var("DATARIG_TEST_MYSQL_SSLMODE").is_ok_and(|m| !m.eq_ignore_ascii_case("DISABLED")) {
        return;
    }
    let mut admin = side(&admin).await;
    let mariadb = is_mariadb(&mut admin).await;
    // As the server writes them: MySQL `0`, MariaDB `OFF`.
    let off = if mariadb { "OFF" } else { "0" };
    for (role, read_only) in [(SessionRole::Meta, false), (SessionRole::Monitor, false), (SessionRole::Query, true)] {
        let d = Arc::new(MisreportDialer { unkept: true, ..MisreportDialer::default() });
        let changed = d.changed.clone();
        let o = ConnectOptions::new(PAGE, role, &tag(test))
            .read_only(read_only)
            .dialer(Some(DialerRef(d as Arc<dyn Dialer>)));
        let (tx, mut rx) = unbounded_channel();
        let session = MyDriver.connect(&profile(&url), role, o, tx);
        let mut unconfirmed = Vec::new();
        let opened = loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
                Some(DbEvent::Connected) => break Ok(()),
                Some(DbEvent::ConnectFailed { error, .. }) => break Err(error),
                Some(DbEvent::ReadOnlyUnconfirmed(detail)) => unconfirmed.push(detail),
                Some(_) => {}
                None => panic!("closed"),
            }
        };
        assert!(changed.load(std::sync::atomic::Ordering::SeqCst) > 0, "{role:?}: the set-up was not changed");
        let text = match (role, opened) {
            (SessionRole::Query, Err(DbError::Connection(fault))) => {
                assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
                fault.to_string()
            }
            (SessionRole::Query, other) => panic!("the query session must be refused: {other:?}"),
            (_, Ok(())) => {
                assert_eq!(unconfirmed.len(), 1, "{role:?}: {unconfirmed:?}");
                unconfirmed.remove(0)
            }
            (_, Err(e)) => panic!("{role:?} must open: {e:?}"),
        };
        assert!(text.starts_with("the server did not make the session read-only (reported "), "{role:?}: {text}");
        assert!(text.contains("; asked: ") && text.contains(&format!("_read_only {off}, ")), "{role:?}: {text}");
        assert_eq!(text.contains("super_read_only "), !mariadb, "{role:?}: {text}");
        drop(session);
    }
}

/// A read-only profile's query session with start-up statements, whose server does not keep
/// the setting, is refused before they run: they never run on a writable session.
#[tokio::test(flavor = "multi_thread")]
async fn startup_statements_never_run_on_a_session_the_server_did_not_keep_read_only() {
    let test = "startup_statements_never_run_on_a_session_the_server_did_not_keep_read_only";
    let Some((url, admin)) = urls(test) else { return };
    // Over TLS the bytes cannot be changed.
    if std::env::var("DATARIG_TEST_MYSQL_SSLMODE").is_ok_and(|m| !m.eq_ignore_ascii_case("DISABLED")) {
        return;
    }
    let t = Table::make(&admin, "unkept_startup", &["CREATE TABLE {t} (id INT)"]).await;
    let d = Arc::new(MisreportDialer { unkept: true, ..MisreportDialer::default() });
    let changed = d.changed.clone();
    let sql = vec![datarig_core::driver::SessionStatement {
        sql: format!("INSERT INTO {} VALUES (1)", t.q()),
        per_transaction: None,
        identity: false,
    }];
    let o = ConnectOptions::new(PAGE, SessionRole::Query, &tag(test))
        .read_only(true)
        .session_sql(sql)
        .dialer(Some(DialerRef(d as Arc<dyn Dialer>)));
    let (tx, mut rx) = unbounded_channel();
    let session = MyDriver.connect(&profile(&url), SessionRole::Query, o, tx);
    let refused = loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an answer") {
            Some(DbEvent::Connected) => panic!("the session must be refused"),
            Some(DbEvent::ConnectFailed { error, .. }) => break error,
            Some(_) => {}
            None => panic!("closed"),
        }
    };
    drop(session);
    assert!(changed.load(std::sync::atomic::Ordering::SeqCst) > 0, "the set-up was not changed");
    let DbError::Connection(fault) = &refused else { panic!("{refused:?}") };
    let text = fault.to_string();
    assert!(text.starts_with("the server did not make the session read-only (reported "), "{text}");
    let mut side = side(&admin).await;
    let rows: Option<u64> = side.query_first(format!("SELECT COUNT(*) FROM {}", t.q())).await.unwrap();
    assert_eq!(rows, Some(0), "the start-up statement ran");
    side.disconnect().await.unwrap();
}

/// MariaDB reads MySQL's optimizer hints as a comment, so the allowlist's lookup goes bounded by
/// `SET STATEMENT … FOR`, and the session's own limits are read apart before it (inside it they
/// would read as the bound's). A session that does not wait for locks and stops statements after
/// 0.5 s keeps both for its bounded count: never a longer wait.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_own_reads_are_bounded_and_keep_the_sessions_shorter_limits() {
    let test = "mariadb_own_reads_are_bounded_and_keep_the_sessions_shorter_limits";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "ownbound", 50).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let evs = c.run(1, &["SELECT CONNECTION_ID()"]).await;
    let id: u64 = page_of(&evs).1[0][0].as_deref().unwrap().parse().unwrap();
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let limit = Some(Duration::from_secs(30));
    c.ok(2, "SET SESSION lock_wait_timeout = 0").await;
    c.ok(3, "SET SESSION max_statement_time = 0.5").await;
    assert_eq!(count_within(&mut c, 4, &counted, limit).await.0, Ok(40));
    let mut a = side(&admin).await;
    // The history can show the lookup before the count that followed it: read until it shows the
    // count too (or 5 s have passed).
    let counted_with_own = "SET STATEMENT max_statement_time = 0.5, lock_wait_timeout = 0 FOR";
    let deadline = Instant::now() + Duration::from_secs(5);
    let ran = loop {
        let ran = statements_of(&mut a, id).await;
        if ran.iter().any(|q| q.starts_with(counted_with_own)) || Instant::now() > deadline {
            break ran;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let bound = "SET STATEMENT max_statement_time = IF(@@SESSION.max_statement_time = 0, 10, \
                 LEAST(@@SESSION.max_statement_time, 10)), lock_wait_timeout = LEAST(@@SESSION.lock_wait_timeout, 2) \
                 FOR SELECT ";
    let lookup = ran.iter().position(|q| q.starts_with(bound)).unwrap_or_else(|| panic!("a bounded lookup: {ran:?}"));
    let session = &ran[lookup - 1];
    assert!(session.starts_with("SELECT @@SESSION."), "the session's own, unbounded: {ran:?}");
    assert!(session.ends_with("@@SESSION.max_statement_time, @@SESSION.lock_wait_timeout, @@SESSION.max_sort_length"));
    // The count went with the session's own limits as they were read: 0.5 s, no lock wait.
    assert!(ran[lookup + 1..].iter().any(|q| q.starts_with(counted_with_own)), "{ran:?}");
    // Behind a lock another session holds the count does not wait.
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let (got, took) = count_within(&mut c, 5, &counted, limit).await;
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    assert!(matches!(got, Err(DbError::LockTimeout(_))), "{got:?}");
    assert!(took < Duration::from_millis(900), "no wait: {took:?}");
    let evs = c.run(6, &["SELECT @@SESSION.lock_wait_timeout, @@SESSION.max_statement_time"]).await;
    let (_, values, _) = page_of(&evs);
    assert_eq!(values[0][0].as_deref(), Some("0"), "the user's own stays");
    assert_eq!(values[0][1].as_deref(), Some("0.500000"), "the user's own stays");
    a.disconnect().await.unwrap();
}

/// On MariaDB the allowlist asks in two statements: the session's own values, then the lookup.
/// A cancel that comes while the first one's answer is on its way finds nothing running at the
/// server: the lookup is then not sent, the count is answered cancelled once, the session is idle
/// again (a cancel now sends no kill) and goes on. A connection lost on the first statement ends
/// the count once without the lookup, and the session is lost.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_a_cancel_or_a_lost_connection_between_the_allowlists_statements() {
    let test = "mariadb_a_cancel_or_a_lost_connection_between_the_allowlists_statements";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        only_on_mariadb(test);
        return;
    }
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, "between", 50).await;
    let rows = format!("SELECT * FROM {} WHERE (id > 10)", t.q());
    let counted = format!("SELECT COUNT(*) FROM (\n{rows}\n) AS datarig_count");
    let count = |id| DbCommand::Count { id, sql: counted.clone(), limit: Some(Duration::from_secs(30)) };
    // The first statement reads the session's values; only the lookup is bounded this way.
    let (first, lookup) = ("@@SESSION.max_sort_length", "SET STATEMENT max_statement_time = IF(");
    let one_answer = |evs: &[DbEvent]| evs.iter().filter(|e| matches!(e, DbEvent::Counted { .. })).count();

    // A cancel while the first answer is held back.
    let Some((mut c, tap)) = tapped(&url, test).await else { return };
    tap.clear();
    tap.hold_after(first);
    c.session.send(count(1));
    until("the session's values were asked", || tap.held()).await;
    c.session.cancel();
    until("the kill went out", || tap.written().contains("KILL QUERY")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    tap.release();
    assert_eq!(read_answer(&mut c).await, Err(DbError::Cancelled));
    let written = tap.written();
    assert!(!written.contains(lookup), "the lookup is not sent: {written}");
    assert!(!written.contains("COUNT(*) FROM ("), "nor the count: {written}");
    // Idle: a cancel now has nothing to kill.
    tap.clear();
    c.session.cancel();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!tap.written().contains("KILL QUERY"), "{}", tap.written());
    let evs = c.run(2, &["SELECT 1"]).await;
    assert_eq!(one_answer(&evs), 0, "answered once: {evs:?}");
    assert_eq!(page_of(&evs).1, &vec![vec![Some("1".to_string())]]);
    c.session.send(count(3));
    assert_eq!(read_answer(&mut c).await, Ok(40), "the session goes on");
    assert!(tap.written().contains(lookup), "a count not cancelled asks the lookup");

    // The connection lost on the first statement: the session kills its own connection there.
    let evs = c.run(4, &["SELECT CONNECTION_ID()"]).await;
    let id = page_of(&evs).1[0][0].clone().unwrap();
    let kill = format!("KILL {id} -- ");
    assert!(kill.len() <= "SELECT @@SESSION.".len(), "{kill}");
    tap.clear();
    tap.swap("SELECT @@SESSION.", &kill);
    c.session.send(count(5));
    let mut evs = Vec::new();
    loop {
        let ev = c.next(20).await;
        let lost = matches!(ev, DbEvent::Lost { .. });
        evs.push(ev);
        if lost {
            break;
        }
    }
    assert_eq!(one_answer(&evs), 1, "{evs:?}");
    let answer = evs.iter().find_map(|e| match e {
        DbEvent::Counted { id: 5, result, .. } => Some(result.clone()),
        _ => None,
    });
    assert!(matches!(answer, Some(Err(ref e)) if *e != DbError::Cancelled), "{evs:?}");
    let written = tap.written();
    // (What was written is the text before the swap.)
    assert!(
        written.contains("@@SESSION.max_sort_length") && !written.contains(lookup),
        "the lookup is not sent: {written}"
    );
    assert!(tokio::time::timeout(Duration::from_millis(500), c.rx.recv()).await.ok().flatten().is_none());
    // Another session runs as ever.
    let mut d = Conn::open(&url, SessionRole::Query, false, test).await;
    assert_eq!(count_within(&mut d, 1, &counted, Some(Duration::from_secs(30))).await.0, Ok(40));
}

// ── a count without a time limit behind a lock ────────────────────────────

/// A count or a group count (`group`) without a time limit (`[results] count_timeout = "off"`)
/// behind a metadata lock another session holds (`LOCK TABLES … WRITE`), for test `test`: it
/// gives up waiting for the lock after 1 s (`LockTimeout`), as one with a time limit does, and
/// does not wait for the lock to go. No time limit is added: nothing of the bound stays on the
/// session, and the session's own lock wait and time limit are as they were. One with a time
/// limit is unchanged. Free, each counts as before.
async fn off_behind_a_lock(test: &'static str, group: bool) {
    let Some((url, admin)) = urls(test) else { return };
    let _end = EndSessions { admin: admin.clone(), test };
    let t = numbers(&admin, if group { "offgroup" } else { "offcount" }, 50).await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    mariadb(&url).await;
    let sql = match group {
        true => group_sql(&t.name, "v", ("varchar", ValueKind::Text), None),
        false => format!("SELECT COUNT(*) FROM (\nSELECT * FROM {} WHERE (id > 10)\n) AS datarig_count", t.q()),
    };
    let ask = |id, limit| match group {
        true => DbCommand::GroupCount { id, sql: sql.clone(), limit },
        false => DbCommand::Count { id, sql: sql.clone(), limit },
    };
    let answered = move |id| {
        move |e: &DbEvent| match e {
            DbEvent::Counted { id: i, .. } | DbEvent::GroupCounted { id: i, .. } => *i == id,
            _ => false,
        }
    };
    // What a count answered: the number of rows or of values, or why not.
    fn said(e: &DbEvent) -> Result<u64, DbError> {
        match e {
            DbEvent::Counted { result, .. } => result.clone(),
            DbEvent::GroupCounted { result, .. } => {
                result.as_ref().map(|g| group_pairs(g).len() as u64).map_err(Clone::clone)
            }
            other => panic!("{other:?}"),
        }
    }
    async fn limits(c: &mut Conn, id: u64) -> Vec<Cell> {
        let timeout = if mariadb_cached() { "max_statement_time" } else { "max_execution_time" };
        let evs = c.run(id, &[&format!("SELECT @@SESSION.{timeout}, @@SESSION.lock_wait_timeout")]).await;
        page_of(&evs).1[0].clone()
    }
    let free = if group { 50 } else { 40 };
    c.ok(1, "SET SESSION lock_wait_timeout = 73").await;
    let own = limits(&mut c, 2).await;
    assert_eq!(own[1].as_deref(), Some("73"));
    // Free: counted as before.
    c.session.send(ask(3, None));
    assert_eq!(said(&c.wait(answered(3), 30).await), Ok(free));
    // Held by another session until the checks below are done.
    let mut b = side(&url).await;
    b.query_drop(format!("LOCK TABLES {} WRITE", t.q())).await.unwrap();
    let t0 = Instant::now();
    c.session.send(ask(4, None));
    let off = answer_within(&mut c, 10, answered(4)).await;
    let off_took = t0.elapsed();
    // With a time limit, as before: the lock wait's 1 s.
    let t0 = Instant::now();
    let limited = match off {
        Some(_) => {
            c.session.send(ask(5, Some(Duration::from_secs(30))));
            Some((said(&c.wait(answered(5), 30).await), t0.elapsed()))
        }
        None => None,
    };
    b.query_drop("UNLOCK TABLES").await.unwrap();
    b.disconnect().await.unwrap();
    let Some(off) = off else {
        // Gone from the table now: the count still waiting answers.
        let late = said(&c.wait(answered(4), 30).await);
        panic!("without a time limit it still waited behind the lock after {off_took:?} (then: {late:?})")
    };
    let off = said(&off);
    assert!(matches!(off, Err(DbError::LockTimeout(_))), "{off:?}");
    assert!(off_took >= Duration::from_secs(1) && off_took < Duration::from_secs(10), "{off_took:?}");
    let (result, took) = limited.expect("asked");
    assert!(matches!(result, Err(DbError::LockTimeout(_))), "{result:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(10), "{took:?}");
    // Nothing of the bound stays, and no time limit was added.
    assert_eq!(limits(&mut c, 6).await, own, "the session's own");
    // Free again: counted as before.
    c.session.send(ask(7, None));
    assert_eq!(said(&c.wait(answered(7), 30).await), Ok(free));
}

/// The answer `pred` picks within `secs`, or `None` when none came by then.
async fn answer_within(c: &mut Conn, secs: u64, pred: impl Fn(&DbEvent) -> bool) -> Option<DbEvent> {
    tokio::time::timeout(Duration::from_secs(secs), c.wait(pred, 600)).await.ok()
}

/// A statement with a comment that holds an executable comment is split as written in every
/// reading. MySQL runs `/*! … */`; MariaDB runs `/*! … */` and refuses text holding `/*M!`
/// before it is sent.
#[tokio::test(flavor = "multi_thread")]
async fn comments_holding_executable_comments_reach_the_server_as_written() {
    let test = "comments_holding_executable_comments_reach_the_server";
    let Some(url) = my_url(test) else { return };
    let maria = mariadb(&url).await;
    // (written, the row MariaDB answers, the row MySQL answers)
    let cases: [(&str, &[&str], &[&str]); 4] = [
        ("SELECT 1 /* a /* b */ /*M! , 2 */", &["1", "2"], &["1"]),
        ("SELECT 1 /* a /* b */ /*! , 2 */", &["1", "2"], &["1", "2"]),
        ("SELECT 5--1 /*M! , 2 */", &["6", "2"], &["6"]),
        ("SELECT 5--1 /*! , 2 */", &["6", "2"], &["6", "2"]),
    ];
    let mode = MySqlMode::default();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut id = 0;
    for (written, on_maria, on_mysql) in cases {
        for d in [Dialect::MySql(mode), Dialect::MariaDb(mode), Dialect::Postgres] {
            let sent: Vec<&str> =
                datarig_core::sql::split::split_in(written, d).iter().map(|s| s.body(written)).collect();
            assert_eq!(sent, [written], "{d:?}");
            id += 1;
            let evs = c.run(id, &sent).await;
            let row: Option<Vec<String>> = evs.iter().find_map(|e| match e {
                DbEvent::Page { rows, .. } => {
                    rows.first().map(|r| r.iter().map(|v| v.clone().unwrap_or_default()).collect())
                }
                _ => None,
            });
            if maria && written.contains("/*M!") {
                assert!(
                    matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CommentUnsupported, .. })),
                    "{d:?} {written}: {evs:?}"
                );
                continue;
            }
            let want = if maria { on_maria } else { on_mysql };
            assert_eq!(
                row.as_deref(),
                Some(want.iter().map(|s| s.to_string()).collect::<Vec<_>>().as_slice()),
                "{d:?} {written} (MariaDB {maria}): {evs:?}"
            );
        }
    }
}

/// [`off_behind_a_lock`] for a count of a result's rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_count_without_a_time_limit_gives_up_behind_a_lock() {
    off_behind_a_lock("a_count_without_a_time_limit_gives_up_behind_a_lock", false).await;
}

/// [`off_behind_a_lock`] for a count of a column's values.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_count_without_a_time_limit_gives_up_behind_a_lock() {
    off_behind_a_lock("a_group_count_without_a_time_limit_gives_up_behind_a_lock", true).await;
}

/// `ANALYZE <statement>`: MariaDB runs the statement (with `FORMAT=JSON` too) to measure it, so
/// it is undone as `EXPLAIN ANALYZE` is: sent in a transaction of its own that is rolled back,
/// the table keeps its rows. MySQL refuses the text (inside the same transaction). A table the
/// rollback does not reach (MyISAM) refuses it unsent, and so does a read-only session. `ANALYZE
/// TABLE` runs on both.
#[tokio::test(flavor = "multi_thread")]
async fn analyze_of_a_statement_is_rolled_back_on_mariadb() {
    let test = "analyze_of_a_statement_is_rolled_back_on_mariadb";
    let Some((url, admin)) = urls(test) else { return };
    let maria = mariadb(&url).await;
    let t = Table::make(&url, "analyze", &["CREATE TABLE {t} (id INT PRIMARY KEY, v INT)"]).await;
    let q = t.q();
    let mut side_c = side(&url).await;
    side_c.query_drop(format!("INSERT INTO {q} VALUES (1, 1), (2, 1), (3, 1)")).await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut id = 0;
    for prefix in ["ANALYZE ", "ANALYZE FORMAT=JSON "] {
        for stmt in [format!("DELETE FROM {q}"), format!("UPDATE {q} SET v = 2")] {
            let sql = format!("{prefix}{stmt}");
            for judge in [Judge::mysql(MySqlMode::default()), Judge::mariadb(MySqlMode::default())] {
                let r = datarig_core::sql::risk::mysql::classify(&sql, judge);
                assert!(r.rolls_back() && r.rollback_matters(), "{sql}");
            }
            id += 1;
            let evs = c.run(id, &[sql.as_str()]).await;
            let failed = matches!(evs.last(), Some(DbEvent::Failed { .. }));
            let left: Vec<(i32, i32)> = side_c.query(format!("SELECT id, v FROM {q} ORDER BY id")).await.unwrap();
            assert_eq!(left, [(1, 1), (2, 1), (3, 1)], "{sql}: rolled back: {evs:?}");
            assert_eq!(failed, !maria, "{sql}: {evs:?}");
            assert!(!evs.iter().any(|e| matches!(e, DbEvent::TxOpen(true))), "{sql}: no transaction left: {evs:?}");
        }
    }
    // A table the rollback does not reach: refused, nothing sent.
    let fill = "INSERT INTO {t} VALUES (1, 1), (2, 1)";
    let m =
        Table::make(&admin, "analyze_myisam", &["CREATE TABLE {t} (id INT PRIMARY KEY, v INT) ENGINE=MyISAM", fill])
            .await;
    id += 1;
    let evs = c.run(id, &[&format!("ANALYZE FORMAT=JSON DELETE FROM {}", m.q())]).await;
    match evs.last() {
        Some(DbEvent::Failed { error: DbError::NotUndoable(tables), .. }) => {
            assert_eq!(tables, &[format!("shop.{} (MyISAM)", m.name)]);
        }
        other => panic!("{other:?}"),
    }
    id += 1;
    assert_eq!(rows_in(&mut c, id, &m.q()).await, "2");
    // A read-only session refuses the write before anything.
    let mut ro = Conn::open(&url, SessionRole::Query, true, test).await;
    let evs = ro.run(1, &[&format!("ANALYZE UPDATE {q} SET v = 3")]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{evs:?}");
    let sql = format!("ANALYZE TABLE {q}");
    assert_eq!(
        datarig_core::sql::risk::mysql::classify(&sql, Judge::mysql(MySqlMode::default())).class,
        datarig_core::sql::risk::Class::Maintenance
    );
    id += 1;
    let evs = c.run(id, &[sql.as_str()]).await;
    assert!(!matches!(evs.last(), Some(DbEvent::Failed { .. })), "{evs:?}");
    side_c.disconnect().await.unwrap();
}

/// MariaDB's measured plans as each server version writes them (CI runs 11.4 and 10.11): the
/// answer of `ANALYZE FORMAT=JSON` of a read, a join with a sort, a subquery and a write is one
/// row of one column `ANALYZE`, read as a measured plan with its rows and loops. The version and
/// the shape are printed as a `MARIADB` line, so a run on another version records what it saw.
#[tokio::test(flavor = "multi_thread")]
async fn mariadb_measured_plans_are_read_on_this_version() {
    let test = "mariadb_measured_plans_are_read_on_this_version";
    let Some(url) = my_url(test) else { return };
    if !mariadb(&url).await {
        return only_on_mariadb(test);
    }
    let t = Table::make(&url, "measured", &["CREATE TABLE {t} (id INT PRIMARY KEY, v INT, KEY (v))"]).await;
    let q = t.q();
    let mut side_c = side(&url).await;
    side_c.query_drop(format!("INSERT INTO {q} VALUES (1, 1), (2, 1), (3, 2), (4, 3)")).await.unwrap();
    let version: String = side_c.query_first("SELECT VERSION()").await.unwrap().unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let f = datarig_core::driver::ExplainFormat::MariaDbJson;
    let statements = [
        format!("SELECT * FROM {q} WHERE v = 1"),
        format!("SELECT a.v, COUNT(*) FROM {q} a JOIN {q} b ON b.v = a.v GROUP BY a.v ORDER BY 2 DESC"),
        format!("SELECT * FROM {q} WHERE id IN (SELECT v FROM {q})"),
        format!("UPDATE {q} SET v = v + 1 WHERE id > 2"),
    ];
    for (n, stmt) in statements.iter().enumerate() {
        let sql = f.explain_sql(stmt, true);
        assert!(sql.starts_with("ANALYZE FORMAT=JSON "), "{sql}");
        let evs = c.run(100 + n as u64, &[sql.as_str()]).await;
        let (columns, rows, _) = page_of(&evs);
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        let (plan, _) = f.plan_of(columns, rows).unwrap_or_else(|| panic!("{version}: {stmt}: {names:?} {rows:?}"));
        assert!(plan.analyzed, "{version}: {stmt}");
        assert!(plan.nodes.iter().any(|n| n.actual.is_some()), "{version}: {stmt}: measured rows");
        let _ = writeln!(std::io::stderr(), "MARIADB {test}: {version}: {names:?}, {} nodes: {stmt}", plan.nodes.len());
    }
    let left: Vec<(i32, i32)> = side_c.query(format!("SELECT id, v FROM {q} ORDER BY id")).await.unwrap();
    assert_eq!(left, [(1, 1), (2, 1), (3, 2), (4, 3)], "the measured write was rolled back");
    side_c.disconnect().await.unwrap();
}

/// On MariaDB a statement that takes a sequence's next value is a change: a read-only session
/// refuses it before sending it (the sequence keeps its value), and it is never run again for
/// a later page. MySQL has no sequences.
#[tokio::test(flavor = "multi_thread")]
async fn a_sequence_value_is_never_taken_again_or_on_a_read_only_profile() {
    let test = "a_sequence_value_is_never_taken_again_or_on_a_read_only_profile";
    let Some((url, admin)) = urls(test) else { return };
    if !mariadb(&url).await {
        return only_on_mariadb(test);
    }
    let seq = format!("zz_it_seq_{}", std::process::id());
    let mut a = side(&admin).await;
    // No cache: the sequence's state shows every value taken.
    a.query_drop(format!("DROP SEQUENCE IF EXISTS shop.{seq}")).await.unwrap();
    a.query_drop(format!("CREATE SEQUENCE shop.{seq} NOCACHE")).await.unwrap();
    let _drop = Cleanup { url: admin.clone(), sql: format!("DROP SEQUENCE IF EXISTS shop.{seq}") };
    let sql = format!("SELECT NEXT VALUE FOR shop.{seq}");
    let mut ro = Conn::open(&url, SessionRole::Query, true, test).await;
    let evs = ro.run(1, &[sql.as_str()]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ReadWriteRefused, .. })), "{evs:?}");
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    c.session.send(DbCommand::CheckRepeat { id: 2, sql: sql.clone() });
    let got = c.wait(|e| matches!(e, DbEvent::RepeatChecked { .. }), 30).await;
    assert!(
        matches!(
            got,
            DbEvent::RepeatChecked {
                result: Err(DbError::NotRepeatable(datarig_core::sql::risk::repeat::NotRepeatable::Writes)),
                ..
            }
        ),
        "{got:?}"
    );
    // Never taken by the refused run: the next value is the first.
    let first: Option<i64> = a.query_first(sql.as_str()).await.unwrap();
    assert_eq!(first, Some(1));
    // A paged result that takes a value per row: its first page runs as the user sent it, its
    // next page is never run again, and the sequence moves no further.
    let t = numbers(&admin, "seqpage", 1200).await;
    let paged = format!("SELECT NEXT VALUE FOR shop.{seq} AS n FROM {} ORDER BY id", t.q());
    let evs = c.run(3, &[paged.as_str()]).await;
    assert_eq!(page_of(&evs).1.len(), PAGE);
    let state = format!("SELECT next_not_cached_value FROM shop.{seq}");
    let before: Option<i64> = a.query_first(state.as_str()).await.unwrap();
    match resumed(&mut c, 4, &paged, PAGE as u64).await.pop() {
        Some(DbEvent::Failed { error: DbError::NotRepeatable(r), .. }) => {
            assert_eq!(r, datarig_core::sql::risk::repeat::NotRepeatable::Writes)
        }
        other => panic!("{other:?}"),
    }
    let after: Option<i64> = a.query_first(state.as_str()).await.unwrap();
    assert_eq!(after, before);
    // A table named `nextval` is read and paged as any other.
    let db = run_database("seqdb");
    a.query_drop(format!("CREATE DATABASE {db}")).await.unwrap();
    let _drop_db = Cleanup { url: admin.clone(), sql: format!("DROP DATABASE IF EXISTS {db}") };
    a.query_drop(format!("CREATE TABLE {db}.nextval (id INT PRIMARY KEY) SELECT id FROM {}", t.q())).await.unwrap();
    // Read by the administrator, who reads every database (no grant is left behind).
    let named = format!("SELECT id FROM {db}.nextval ORDER BY id");
    let mut ro = Conn::open(&admin, SessionRole::Query, true, test).await;
    let mut c = Conn::open(&admin, SessionRole::Query, false, test).await;
    for (id, conn) in [(5, &mut ro), (6, &mut c)] {
        let evs = conn.run(id, &[named.as_str()]).await;
        assert_eq!(page_of(&evs).1.len(), PAGE, "{evs:?}");
    }
    let evs = resumed(&mut c, 7, &named, PAGE as u64).await;
    assert_eq!(first_cells(page_of(&evs).1).first().cloned(), Some(Some("501".into())));
    a.disconnect().await.unwrap();
}

/// The sql mode a run said last (its `Language`), if it said one.
fn said_mode(evs: &[DbEvent]) -> Option<MySqlMode> {
    evs.iter().rev().find_map(|e| match e {
        DbEvent::Language(Language::Sql(Dialect::MySql(m) | Dialect::MariaDb(m))) => Some(*m),
        _ => None,
    })
}

/// A session follows its client character set, however it is set (`SET NAMES`, `SET CHARACTER
/// SET`, `SET … character_set_client`, each a session's own setting): in one whose bytes datarig
/// does not read as the server does (`gbk`, `sjis`, `big5`, `cp932`), the session's language says
/// so and a harmless `SELECT` asks for a confirmation; back in `utf8mb4` (or `utf8mb3`) it does
/// not.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_client_charset_makes_every_statement_ask() {
    let Some(url) = my_url("a_foreign_client_charset_makes_every_statement_ask") else { return };
    let mut c = Conn::start(&url, SessionRole::Query, false, "charset");
    let DbEvent::Language(first) = c.wait(|e| matches!(e, DbEvent::Language(_)), 15).await else { unreachable!() };
    c.wait(|e| matches!(e, DbEvent::Connected), 15).await;
    let asks =
        |lang: Language| datarig_core::sql::risk::Classifier::classify_once(lang, "SELECT 1").confirm(false).is_some();
    assert!(!asks(first), "{first:?}");
    let steps = [
        ("SET NAMES gbk", true),
        ("SET NAMES utf8mb4", false),
        ("SET NAMES sjis", true),
        ("SET SESSION character_set_client = utf8mb4", false),
        ("SET CHARACTER SET big5", true),
        ("SET @@character_set_client = 'utf8mb3'", false),
        ("SET @@SESSION.character_set_client = cp932", true),
        ("SET NAMES utf8mb4", false),
    ];
    for (id, (sql, foreign)) in (1..).zip(steps) {
        let evs = c.run(id, &[sql]).await;
        assert!(matches!(evs.last(), Some(DbEvent::Done { .. })), "{sql}: {evs:?}");
        let mode = said_mode(&evs).unwrap_or_else(|| panic!("{sql}: the language is said: {evs:?}"));
        assert_eq!(mode.foreign_charset, foreign, "{sql}: {mode:?}");
        let lang = evs
            .iter()
            .rev()
            .find_map(|e| if let DbEvent::Language(l) = e { Some(*l) } else { None })
            .expect("a language");
        assert_eq!(asks(lang), foreign, "{sql}: a harmless SELECT asks only in a foreign set");
        // The session itself runs what it is sent, whatever the set.
        let evs = c.run(100 + id, &["SELECT 1"]).await;
        assert!(!matches!(evs.last(), Some(DbEvent::Failed { .. })), "{sql}: {evs:?}");
    }
}

/// A run stops as soon as the session learns its client character set became one the app does
/// not read, whatever statement did it: an `EXECUTE` of a statement prepared before (`SET NAMES
/// gbk`, which the run's own text does not show) stops it after the `EXECUTE`, and the statement
/// after it is not sent. A procedure that runs `SET NAMES gbk` does not: the server gives the
/// session its client character set back when the procedure ends, so the run goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_charset_turned_foreign_during_a_run_stops_it() {
    let Some((url, admin)) = urls("a_charset_turned_foreign_during_a_run_stops_it") else { return };
    let p = format!("zz_it_names_{}", std::process::id());
    let _p = Cleanup { url: admin.clone(), sql: format!("DROP PROCEDURE IF EXISTS shop.{p}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP PROCEDURE IF EXISTS shop.{p}")).await.unwrap();
    a.query_drop(format!("CREATE PROCEDURE shop.{p}() SQL SECURITY INVOKER SET NAMES gbk")).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, "charsetcall").await;
    let client = async |c: &mut Conn, id: u64| {
        let evs = c.run(id, &["SELECT @@SESSION.character_set_client"]).await;
        page_of(&evs).1[0][0].clone()
    };
    // The procedure: the client's set is given back, the run goes on.
    let evs = c.run(1, &[&format!("CALL shop.{p}()"), "SELECT 'sent'"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Page { .. })), "{evs:?}");
    assert_eq!(client(&mut c, 2).await.as_deref(), Some("utf8mb4"));
    c.ok(3, "SET NAMES utf8mb4").await;
    // A prepared `SET NAMES gbk`, run by an `EXECUTE` before another statement: the run stops.
    c.ok(4, "PREPARE zz_it_names FROM 'SET NAMES gbk'").await;
    let evs = c.run(5, &["EXECUTE zz_it_names", "SELECT 'not sent'"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CharsetChangedInRun, .. })), "{evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Page { .. })), "the statement after it is not sent: {evs:?}");
    assert!(said_mode(&evs).is_some_and(|m| m.foreign_charset), "the language says it: {evs:?}");
    assert_eq!(client(&mut c, 6).await.as_deref(), Some("gbk"), "the EXECUTE ran");
    c.ok(7, "SET NAMES utf8mb4").await;
    c.ok(8, "DEALLOCATE PREPARE zz_it_names").await;
}

/// A script as a dump tool writes it (executable comments that save, set and give back the
/// client's character set, a table in `utf8mb4`) runs whole on a session in `utf8mb4`; a run with
/// `SET NAMES gbk` in its middle stops right after it, the statement after it not sent; and in
/// that session no text outside ASCII is sent, nor after it while it stays so.
#[tokio::test(flavor = "multi_thread")]
async fn a_dump_style_script_runs_whole_and_a_switch_stops_the_run() {
    let Some((url, admin)) = urls("a_dump_style_script_runs_whole_and_a_switch_stops_the_run") else { return };
    let t = format!("zz_it_dump_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS shop.{t}") };
    let mut c = Conn::open(&url, SessionRole::Query, false, "dump").await;
    let script = [
        "/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */".to_string(),
        "/*!40101 SET NAMES utf8mb4 */".to_string(),
        format!(
            "CREATE TABLE shop.`{t}` (`id` int NOT NULL, `v` varchar(8), PRIMARY KEY (`id`)) DEFAULT CHARSET=utf8mb4"
        ),
        format!("INSERT INTO shop.`{t}` VALUES (1, 'x')"),
        "/*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */".to_string(),
        format!("SELECT COUNT(*) FROM shop.`{t}`"),
    ];
    let refs: Vec<&str> = script.iter().map(String::as_str).collect();
    let evs = c.run(1, &refs).await;
    let (_, rows, _) = page_of(&evs);
    assert_eq!(*rows, [vec![Some("1".to_string())]], "the script ran whole: {evs:?}");
    let evs = c.run(2, &["SELECT 1", "SET NAMES gbk", "SELECT 'not sent'"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Failed { error: DbError::CharsetChangedInRun, .. })), "{evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, DbEvent::Page { columns: Some(c), .. } if c[0].name == "not sent")));
    let evs = c.run(3, &["SELECT '\u{d45c}'"]).await;
    assert!(
        matches!(evs.last(), Some(DbEvent::Failed { error: DbError::ForeignCharsetText { reconnect: false }, .. })),
        "{evs:?}"
    );
    c.ok(4, "SET NAMES utf8mb4").await;
    let evs = c.run(5, &["SELECT '\u{d45c}'"]).await;
    assert!(matches!(evs.last(), Some(DbEvent::Page { .. })), "back in utf8mb4: {evs:?}");
}

/// A read that names a column such as `names` sends nothing after it on a session in `utf8mb4`:
/// the `FOUND_ROWS()` that follows it in the run counts the table's rows, not another
/// statement's.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_naming_a_charset_word_keeps_found_rows() {
    let Some((url, admin)) = urls("a_read_naming_a_charset_word_keeps_found_rows") else { return };
    let t = format!("zz_it_found_{}", std::process::id());
    let _t = Cleanup { url: admin.clone(), sql: format!("DROP TABLE IF EXISTS shop.{t}") };
    let mut a = side(&admin).await;
    a.query_drop(format!("DROP TABLE IF EXISTS shop.{t}")).await.unwrap();
    a.query_drop(format!("CREATE TABLE shop.{t} (id INT PRIMARY KEY, names VARCHAR(8))")).await.unwrap();
    a.query_drop(format!("INSERT INTO shop.{t} VALUES (1, 'a'), (2, 'b'), (3, 'c')")).await.unwrap();
    a.disconnect().await.unwrap();
    let mut c = Conn::open(&url, SessionRole::Query, false, "foundrows").await;
    let read = format!("SELECT SQL_CALC_FOUND_ROWS names FROM shop.{t} ORDER BY id LIMIT 1");
    let evs = c.run(1, &[&read, "SELECT FOUND_ROWS()"]).await;
    let (_, rows, _) = page_of(&evs);
    assert_eq!(*rows, [vec![Some("3".to_string())]], "{evs:?}");
}

/// `FLOAT(M,D)` and `DOUBLE(M,D)` show `D` digits after the point, as many as the binary value
/// has there (0.1 in a `DOUBLE(30,20)` is `0.10000000000000000555`). The cell editor takes that
/// text back as a value of the column, and the server stores it, written as an edit writes it,
/// as the same value: shown the same and equal to a copy never written.
#[tokio::test(flavor = "multi_thread")]
async fn float_m_d_values_typed_as_shown_are_stored_unchanged() {
    use datarig_core::driver::structure::{ColumnFill, StructureColumn};
    use datarig_core::edit::{Exactness, TableColumn, check_input};
    use datarig_core::export::{Kind, sql_value};
    let test = "float_m_d_values_typed_as_shown_are_stored_unchanged";
    let Some((url, admin)) = urls(test) else { return };
    let mode = MySqlMode {
        ansi_quotes: false,
        no_backslash_escapes: false,
        dollar_quotes: DollarQuotes::NotRead,
        ignore_space: false,
        foreign_charset: false,
    };
    let d = if mariadb(&url).await { Dialect::MariaDb(mode) } else { Dialect::MySql(mode) };
    let types = ["float(20,10)", "float(7,4)", "float(12,9)", "double(30,20)", "double(20,15)", "double(10,3)"];
    let values = ["0.1", "1/3", "2.5", "-0.7", "123.456", "0", "1e-5"];
    let cols: Vec<String> = types.iter().enumerate().map(|(i, t)| format!("c{i} {t}, o{i} {t}")).collect();
    let rows: Vec<String> =
        values.iter().enumerate().map(|(n, v)| format!("({n}, {})", vec![*v; types.len() * 2].join(", "))).collect();
    let t = Table::make(
        &admin,
        "floatmd",
        &[
            &format!("CREATE TABLE {{t}} (id INT PRIMARY KEY, {})", cols.join(", ")),
            &format!("INSERT INTO {{t}} VALUES {}", rows.join(", ")),
        ],
    )
    .await;
    let mut c = Conn::open(&url, SessionRole::Query, false, test).await;
    let mut side = side(&admin).await;
    let mut id = 0;
    for (i, ty) in types.iter().enumerate() {
        let column = TableColumn {
            column: StructureColumn {
                name: format!("c{i}"),
                type_name: ty.to_string(),
                not_null: false,
                default: None,
                fill: ColumnFill::Default,
                enum_labels: Vec::new(),
                collation: None,
                invisible: false,
                base_type: None,
            },
            kind: ValueKind::Float,
            exact: Exactness::Exact,
            repeated: false,
        };
        id += 1;
        let read = format!("SELECT id, c{i} FROM {} ORDER BY id", t.q());
        let evs = c.run(id, &[&read]).await;
        let shown: Vec<(String, String)> =
            page_of(&evs).1.iter().map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap())).collect();
        for (row, text) in &shown {
            assert_eq!(check_input(d, &column, text), Ok(()), "{ty} {text:?} is taken as typed");
            let value = sql_value(d, Kind::from(ValueKind::Float), Some(text));
            side.query_drop(format!("UPDATE {} SET c{i} = {value} WHERE id = {row}", t.q())).await.unwrap();
        }
        let changed: Option<u64> =
            side.query_first(format!("SELECT COUNT(*) FROM {} WHERE NOT (c{i} <=> o{i})", t.q())).await.unwrap();
        assert_eq!(changed, Some(0), "{ty}: every value stored as it was ({shown:?})");
        id += 1;
        let evs = c.run(id, &[&read]).await;
        let again: Vec<(String, String)> =
            page_of(&evs).1.iter().map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap())).collect();
        assert_eq!(again, shown, "{ty}: shown the same");
    }
    side.disconnect().await.unwrap();
}
