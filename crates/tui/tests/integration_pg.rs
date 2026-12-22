//! The explorer -> real PostgreSQL connections, driven through `App` like
//! the binary does. Needs a PostgreSQL loaded with `dev/init/*.sql`.
//!
//! Connection: `DATARIG_TEST_PG_URL` (e.g.
//! `postgres://datarig:datarig@127.0.0.1:55432/datarig`).
//! * unset locally  -> each test prints a visible `SKIPPED` line to stderr and returns;
//! * unset with `DATARIG_REQUIRE_PG=1` (CI's `integration` job) -> the test fails, so that job
//!   can never silently skip. Other CI jobs run without a database and skip like a local run.
//!
//! Tables a test creates are `public.it_*` with a drop guard, and stale ones of killed runs are
//! swept before the first test (see `pg_clean`), so a run leaves `public` empty.

#[path = "../../drivers/postgres/tests/pg_clean/mod.rs"]
mod pg_clean;

#[path = "follow_live/mod.rs"]
mod follow_live;

use datarig_core::config::Config;
use datarig_core::driver::{PagingMode, TxRule};
use datarig_core::profile::{ConnectionConfig, ProfileId};
use datarig_core::secret::{MemoryStore, SecretStore};
use datarig_i18n::Lang;
use datarig_tui::app::explorer::RowKind;
use datarig_tui::app::{App, AppEvent, Focus, PromptPurpose, Startup, TestState};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// Profile with the fields of `url` but without its password (that comes from the store).
fn profile(url: &str) -> ConnectionConfig {
    let d = datarig_core::profile::dsn::parse(url).expect("DATARIG_TEST_PG_URL is a postgres:// URL");
    ConnectionConfig {
        name: "it-pg".into(),
        host: d.host.clone(),
        port: d.port.unwrap_or(5432),
        user: d.user.clone(),
        password: String::new(),
        database: d.database.clone(),
        sslmode: "disable".into(),
        ..ConnectionConfig::test_db()
    }
}

fn app_with(url: &str, stored_password: &str) -> (App, UnboundedReceiver<AppEvent>) {
    app_of(profile(url), stored_password)
}

/// The app of the one profile `p`, its password in the store.
fn app_of(p: ConnectionConfig, stored_password: &str) -> (App, UnboundedReceiver<AppEvent>) {
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), stored_password).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    let (tx, rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    (app, rx)
}

/// The id of the first profile.
fn first(app: &App) -> ProfileId {
    app.profiles[0].id
}

/// Feed background events into the app until `done` (or fail after `secs`).
async fn pump(app: &mut App, rx: &mut UnboundedReceiver<AppEvent>, secs: u64, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done(app) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(ev)) => app.on_app_event(ev),
            Ok(None) => panic!("event channel closed"),
            Err(_) => panic!("timed out after {secs}s (status {:?}, notices {:?})", app.status, app.notices),
        }
    }
}

fn enter(app: &mut App) {
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
}

/// The error line of profile `id`'s node.
fn node_error(app: &App, id: ProfileId) -> String {
    app.conns.get(id).and_then(|c| c.error.as_ref()).map(|m| m.render(&app.i18n).to_string()).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_via_the_explorer_opens_a_console() {
    let Some(url) = pg_url("connect_via_the_explorer_opens_a_console") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let (mut app, mut rx) = app_with(&url, &pw);
    let id = first(&app);
    assert_eq!(app.focus, Focus::Tree);
    assert!(app.conns.attempt().is_none(), "nothing connects before Enter");
    enter(&mut app);
    assert!(app.conns.attempt().is_some());
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    assert_eq!(app.tab().profile, Some(id), "the first connect opens its console");
    assert_eq!(app.focus, Focus::Tree, "the focus stays in the explorer");
    assert_eq!(app.last_used, Some(id));
    // The session works: the explorer gets the schemas of the test DB.
    pump(&mut app, &mut rx, 10, |a| a.conns.catalog(Some(id)).schemas.iter().any(|s| s == "shop")).await;
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| !c.tree.schemas.is_empty())).await;
    // `x` disconnects; the tab stays.
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)));
    assert!(!app.conns.is_connected(id) && app.tab().exec.session.is_none());
    assert_eq!(app.tab().profile, Some(id));
}

/// A rejected login shows the server's error on the profile's node and opens the password
/// prompt. The wrong-password half needs password auth; a local server with `trust` auth
/// accepts any password, so an unknown role (rejected under any auth method) is checked as
/// well. With password auth the server asks the unknown role for a password, and the profile
/// has none saved: the status bar says a password is needed (not that the server could not be
/// reached), and so does Test connection, which asks for the password to test with as a
/// connect asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn wrong_credentials_show_the_error_on_the_node_and_prompt() {
    let Some(url) = pg_url("wrong_credentials_show_the_error_on_the_node_and_prompt") else { return };
    let (mut app, mut rx) = app_with(&url, "definitely-wrong");
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.attempt().is_none()).await;
    let trust = app.conns.is_connected(id);
    if trust {
        assert!(std::env::var_os("CI").is_none(), "CI's PostgreSQL must check passwords");
        eprintln!("note: this server accepted a wrong password (trust auth); checking an unknown role only");
    } else {
        let notice = node_error(&app, id);
        assert!(notice.contains("password authentication failed"), "{notice}");
        assert!(app.overlays.prompt().is_some(), "the password prompt opens");
    }

    let mut bad = profile(&url);
    bad.user = "datarig_no_such_role".into();
    let cfg = Config { connections: vec![bad], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(Arc::new(MemoryStore::new()) as Arc<dyn SecretStore>);
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Profile("it-pg".into()));
    assert!(app.conns.attempt().is_none(), "not before the first frame is on screen");
    app.first_frame_drawn(); // what the binary's event loop does
    assert!(app.conns.attempt().is_some(), "CLI profile connects directly");
    pump(&mut app, &mut rx, 10, |a| a.conns.attempt().is_none()).await;
    let id = first(&app);
    assert!(!app.conns.is_connected(id));
    let notice = node_error(&app, id);
    assert!(
        notice.contains("datarig_no_such_role") || notice.contains("password") || notice.contains("No saved password"),
        "{notice}"
    );
    assert!(app.overlays.prompt().is_some(), "an authentication failure opens the password prompt");
    if trust {
        return;
    }
    // No password was saved, and the server asked for one.
    assert_eq!(notice, "No saved password for this profile");
    let needed = "a password is needed";
    let status = app.status.as_ref().map(|n| n.render(&app.i18n).to_string()).unwrap_or_default();
    assert_eq!(status, format!("Connection failed: {needed}"));
    // Test connection on the profile (`Esc` closes the prompt first, once it was on screen):
    // the same words, and the prompt asks for a password to test with.
    app.overlays.top_drawn(Instant::now());
    tokio::time::sleep(datarig_tui::app::overlay::ARM_DELAY).await;
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.overlays.prompt().is_none());
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)));
    pump(&mut app, &mut rx, 10, |a| a.conn_test.as_ref().is_some_and(|t| t.state != TestState::Running)).await;
    let shown = app.transient.as_ref().map(|(n, _)| n.render(&app.i18n).to_string()).unwrap_or_default();
    assert_eq!(shown, format!("Test failed: {needed}"));
    let prompt = app.overlays.prompt().expect("the password prompt opens for the test");
    assert!(matches!(prompt.purpose, PromptPurpose::Test(_)), "a prompt to test with");
    assert_eq!(prompt.error.render(&app.i18n).to_string(), "No saved password for this profile");
}

/// The password from an environment variable or a command: read at connect time,
/// and the session works.
#[tokio::test(flavor = "multi_thread")]
async fn connect_with_env_and_command_sources() {
    use datarig_core::secret::PasswordSource;
    let Some(url) = pg_url("connect_with_env_and_command_sources") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let mut sources = vec![PasswordSource::Env("DATARIG_IT_PASSWORD".into())];
    if cfg!(unix) {
        // `printf` prints it with a newline; the command source drops one trailing newline.
        sources.push(PasswordSource::Command(format!("printf '%s\\n' '{pw}'")));
    }
    for source in sources {
        let mut p = profile(&url);
        p.set_source(source.clone());
        let cfg = Config { connections: vec![p], ..Config::default() };
        let mut app = App::new(&cfg, None, Lang::En);
        app.set_secret_store(Arc::new(MemoryStore::new()) as Arc<dyn SecretStore>);
        let env_pw = pw.clone();
        app.set_env_lookup(Arc::new(move |k| (k == "DATARIG_IT_PASSWORD").then(|| env_pw.clone())));
        let (tx, mut rx) = unbounded_channel();
        app.start(tx, Startup::Normal);
        let id = first(&app);
        enter(&mut app);
        pump(&mut app, &mut rx, 15, |a| a.conns.is_connected(id) || a.conns.attempt().is_none()).await;
        assert!(app.conns.is_connected(id), "{source:?}: {}", node_error(&app, id));
        pump(&mut app, &mut rx, 10, |a| a.conns.catalog(Some(id)).schemas.iter().any(|s| s == "shop")).await;
    }
    // A wrong password from the command: the server's error, and no prompt (fixed at the source).
    if cfg!(unix) {
        let mut p = profile(&url);
        p.set_source(PasswordSource::Command("printf definitely-wrong".into()));
        let cfg = Config { connections: vec![p], ..Config::default() };
        let mut app = App::new(&cfg, None, Lang::En);
        app.set_secret_store(Arc::new(MemoryStore::new()) as Arc<dyn SecretStore>);
        let (tx, mut rx) = unbounded_channel();
        app.start(tx, Startup::Normal);
        let id = first(&app);
        enter(&mut app);
        pump(&mut app, &mut rx, 15, |a| a.conns.attempt().is_none()).await;
        if !app.conns.is_connected(id) {
            assert!(app.overlays.prompt().is_none(), "no prompt for a command source");
        }
    }
}

// ── tabs: per-tab sessions against the real server ─────────────────

/// A driver session outside the app that looks at the server.
struct Observer {
    session: datarig_core::driver::Session,
    rx: UnboundedReceiver<datarig_core::driver::DbEvent>,
    seq: u64,
}

impl Observer {
    async fn open(url: &str) -> Observer {
        use datarig_core::driver::{ConnectOptions, DbEvent, Driver, SessionRole};
        let cfg =
            ConnectionConfig { name: "observer".into(), dsn: Some(url.to_string()), ..ConnectionConfig::test_db() };
        let (tx, mut rx) = unbounded_channel();
        let opts = ConnectOptions::new(500, SessionRole::Query, "observer");
        let session = datarig_driver_postgres::PgDriver.connect(&cfg, SessionRole::Query, opts, tx);
        loop {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(DbEvent::Connected)) => break,
                Ok(Some(DbEvent::ConnectFailed { error, .. })) => panic!("observer: {error:?}"),
                Ok(Some(_)) => {}
                other => panic!("observer: {other:?}"),
            }
        }
        Observer { session, rx, seq: 0 }
    }

    /// The first column of every row of `sql`.
    async fn column(&mut self, sql: &str) -> Vec<String> {
        use datarig_core::driver::{DbCommand, DbEvent};
        self.seq += 1;
        let id = self.seq;
        self.session.send(DbCommand::Execute {
            max_rows: None,
            id,
            statements: vec![sql.to_string()],
            paging: PagingMode::Hold,
            tx: TxRule::Auto,
        });
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.rx.recv()).await {
                Ok(Some(DbEvent::Page { id: i, rows, .. })) if i == id => {
                    return rows.into_iter().map(|r| r[0].clone().unwrap_or_default()).collect();
                }
                Ok(Some(DbEvent::Failed { id: i, error, .. })) if i == id => panic!("observer: {error:?}"),
                Ok(Some(_)) => {}
                other => panic!("observer: {other:?}"),
            }
        }
    }

    /// Run `sql`, which returns no rows, to its end.
    async fn exec(&mut self, sql: &str) {
        use datarig_core::driver::{DbCommand, DbEvent};
        self.seq += 1;
        let id = self.seq;
        self.session.send(DbCommand::Execute {
            max_rows: None,
            id,
            statements: vec![sql.to_string()],
            paging: PagingMode::Hold,
            tx: TxRule::Auto,
        });
        loop {
            match tokio::time::timeout(Duration::from_secs(10), self.rx.recv()).await {
                Ok(Some(DbEvent::Done { id: i, .. })) if i == id => return,
                Ok(Some(DbEvent::Failed { id: i, error, .. })) if i == id => panic!("observer: {error:?}"),
                Ok(Some(_)) => {}
                other => panic!("observer: {other:?}"),
            }
        }
    }

    /// Connections of the app instance `tag`, as `role count` lines.
    async fn connections(&mut self, tag: &str) -> Vec<String> {
        self.column(&format!(
            "SELECT role || ' ' || n FROM (SELECT split_part(application_name, '-', 2) AS role, count(*) AS n \
             FROM pg_stat_activity WHERE application_name LIKE 'datarig-%-{tag}' GROUP BY 1) c ORDER BY 1"
        ))
        .await
    }

    /// Statements the query sessions of `tag` are running.
    async fn active(&mut self, tag: &str) -> Vec<String> {
        self.column(&format!(
            "SELECT query FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}' AND state = 'active'"
        ))
        .await
    }
}

/// The first cell of tab `i`'s result, once it has one.
fn cell(app: &App, i: usize) -> Option<String> {
    match &app.tabs.iter().nth(i)?.results {
        datarig_tui::app::Results::Rows(rs) => match rs.cell(0, 0) {
            datarig_tui::widgets::grid::CellRef::Here(c) => c.clone(),
            _ => None,
        },
        _ => None,
    }
}

fn idle(app: &App, i: usize) -> bool {
    app.tabs.iter().nth(i).is_some_and(|t| t.exec.running.is_none())
}

/// Two tabs on one profile: a transaction in one is invisible to the other, the profile keeps
/// one metadata connection, and closing a tab mid-query stops the query on the server and rolls
/// its transaction back.
#[tokio::test(flavor = "multi_thread")]
async fn tabs_have_their_own_sessions_and_closing_one_stops_its_query() {
    use datarig_tui::app::action::Action;
    let Some(url) = pg_url("tabs_have_their_own_sessions_and_closing_one_stops_its_query") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("tabs{}", std::process::id());
    let table = format!("it_tabs_{tag}");
    // Dropped last: even a failed assertion leaves no committed table behind.
    let _guard = pg_clean::TableGuard::new(&url, &[&format!("public.{table}")]);
    let (mut app, mut rx) = app_with(&url, &pw);
    app.set_instance_tag(&tag);
    let mut obs = Observer::open(&url).await;
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    assert_eq!(obs.connections(&tag).await, ["meta 1"], "connecting opens the metadata connection only");

    // Tab 1: a transaction that creates a table.
    app.run(vec!["BEGIN".into()]);
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.tx_open).await;
    app.run(vec![format!("CREATE TABLE public.{table} (x int)")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert!(app.tab().exec.tx_open, "still open after a statement");
    // Tab 2 does not see it.
    app.dispatch(Action::NewTab);
    app.run(vec![format!("SELECT count(*) FROM pg_class WHERE relname = '{table}'")]);
    // The result's implicit transaction ends right after its last page.
    pump(&mut app, &mut rx, 10, |a| cell(a, 1).is_some() && !a.tab().exec.tx_open).await;
    assert_eq!(cell(&app, 1).as_deref(), Some("0"), "tab 2 must not see tab 1's transaction");
    assert_eq!(obs.connections(&tag).await, ["meta 1", "q 2"], "one metadata connection, one per tab");

    // Back in tab 1, a row query inside the transaction keeps it open (no commit).
    app.dispatch(Action::GotoTab(1));
    app.run(vec![format!("SELECT count(*) FROM {table}")]);
    pump(&mut app, &mut rx, 10, |a| cell(a, 0).is_some()).await;
    assert!(app.tab().exec.tx_open);
    // A long statement; closing the tab asks, then cancels it and closes the connection.
    app.run(vec!["SELECT pg_sleep(60)".into()]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while obs.active(&tag).await.is_empty() {
        assert!(Instant::now() < deadline, "the statement never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    app.dispatch(Action::CloseTab);
    assert!(app.overlays.confirm().is_some(), "a running query and an open transaction: asked first");
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)));
    assert_eq!(app.tabs.len(), 1);
    let t0 = Instant::now();
    while !obs.active(&tag).await.is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the query still runs {:?} after closing", t0.elapsed());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The transaction was rolled back: the table never existed.
    let t0 = Instant::now();
    loop {
        let left = obs.connections(&tag).await;
        if left == ["meta 1", "q 1"] {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "{left:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(obs.column(&format!("SELECT count(*) FROM pg_class WHERE relname = '{table}'")).await, ["0"]);
    // Quitting closes the rest.
    app.dispatch(Action::Quit);
    assert!(app.quit);
    let t0 = Instant::now();
    while !obs.connections(&tag).await.is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(10), "connections left after quitting");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Idle paging against the real server, with a fake clock and a 5s policy: in
/// autocommit mode closing the idle portal ends the implicit transaction (`idle`, not
/// `idle in transaction`); inside the user's `BEGIN` only the portal closes and the block, with
/// its uncommitted row, stays; a result that fits in one page never leaves anything open.
#[tokio::test(flavor = "multi_thread")]
async fn idle_paging_portal_closes_outside_the_users_transaction_only() {
    use datarig_core::policy::Policy;
    use datarig_tui::app::Paging;
    let Some(url) = pg_url("idle_paging_portal_closes_outside_the_users_transaction_only") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("page{}", std::process::id());
    let table = format!("public.it_page_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    let mut p = profile(&url);
    p.policy = Some("it-short".into());
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let mut cfg = Config { connections: vec![p], ..Config::default() };
    let short =
        Policy { paging: PagingMode::Hold, paging_idle_timeout: Some(Duration::from_secs(5)), ..Policy::default() };
    cfg.policies.insert("it-short", short);
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_instance_tag(&tag);
    let offset = Arc::new(std::sync::Mutex::new(Duration::ZERO));
    let base = Instant::now();
    let o = offset.clone();
    app.set_clock(Arc::new(move || base + *o.lock().unwrap()));
    let advance = |app: &mut App, d: Duration| {
        *offset.lock().unwrap() += d;
        app.on_tick(base + *offset.lock().unwrap());
    };
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let mut obs = Observer::open(&url).await;
    let state = format!("SELECT state FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'");
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;

    // Autocommit: a big result keeps its portal in an implicit transaction.
    app.run(vec!["SELECT * FROM analytics.events".into()]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().exec.paging, Paging::Open { .. }) && a.tab().exec.tx_open).await;
    assert_eq!(obs.column(&state).await, ["idle in transaction"]);
    advance(&mut app, Duration::from_secs(4));
    assert!(matches!(app.tab().exec.paging, Paging::Open { .. }), "not yet");
    advance(&mut app, Duration::from_secs(1));
    assert_eq!(app.tab().exec.paging, Paging::ClosedIdle);
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    assert_eq!(obs.column(&state).await, ["idle"], "the implicit transaction ended");

    // The user's transaction: a committed table, then BEGIN and an uncommitted row.
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 1200) AS x")).unwrap();
    app.run(vec!["BEGIN".into()]);
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.tx_open && idle(a, 0)).await;
    app.run(vec![format!("INSERT INTO {table} VALUES (-1)")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    app.run(vec![format!("SELECT x FROM {table}")]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().exec.paging, Paging::Open { .. })).await;
    // A portal inside the user's transaction is never closed for being idle.
    assert!(matches!(app.tab().exec.paging, Paging::Open { in_block: true, .. }));
    advance(&mut app, Duration::from_secs(60));
    assert!(matches!(app.tab().exec.paging, Paging::Open { in_block: true, .. }), "still open");
    // Nothing closes it; no TxOpen(false) may come.
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(500) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            app.on_app_event(ev);
        }
    }
    assert!(app.tab().exec.tx_open, "the user's transaction stays open");
    assert_eq!(obs.column(&state).await, ["idle in transaction"]);
    assert_eq!(obs.column(&format!("SELECT count(*) FROM {table} WHERE x = -1")).await, ["0"], "still uncommitted");
    app.run(vec![format!("SELECT count(*) FROM {table} WHERE x = -1")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("1"), "the row is still there in the user's transaction");
    assert!(app.tab().exec.tx_open);
    app.run(vec!["ROLLBACK".into()]);
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open && idle(a, 0)).await;

    // Exactly one page (the page size is 500): complete at once, nothing stays open. The page is
    // the answer and its implicit transaction is committed right after it, with nothing said
    // (it never read as open): the server shows the session idle once that `COMMIT` is done,
    // without anything else sent to it.
    app.run(vec!["SELECT generate_series(1, 500)".into()]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
    assert!(!app.tab().exec.tx_open, "never read as open");
    assert_eq!(app.tab().exec.paging, Paging::None);
    let t0 = Instant::now();
    while obs.column(&state).await != ["idle"] {
        // A hang guard, not a measure.
        assert!(t0.elapsed() < Duration::from_secs(10), "the implicit transaction stayed open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// Two profiles on the same database, both connected: Enter on a table of the second one runs
/// in the second one's tab, never in the first one's, and each profile keeps
/// one metadata connection.
#[tokio::test(flavor = "multi_thread")]
async fn two_profiles_on_one_database_route_tables_to_their_own_tab() {
    let Some(url) = pg_url("two_profiles_on_one_database_route_tables_to_their_own_tab") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("two{}", std::process::id());
    let (a, b) = (
        ConnectionConfig { name: "it-a".into(), ..profile(&url) },
        ConnectionConfig { name: "it-b".into(), ..profile(&url) },
    );
    let (ida, idb) = (a.id, b.id);
    let store = Arc::new(MemoryStore::new());
    store.set(&ida.account(), &pw).unwrap();
    store.set(&idb.account(), &pw).unwrap();
    let cfg = Config { connections: vec![a, b], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_instance_tag(&tag);
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let mut obs = Observer::open(&url).await;
    let key = |app: &mut App, c: KeyCode| app.handle_event(Event::Key(KeyEvent::new(c, KeyModifiers::NONE)));
    // Connect both from the explorer: it-a (the cursor starts there), then it-b.
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(ida)).await;
    let select = |app: &mut App, kind: RowKind| {
        let rows = app.explorer_rows();
        let i = rows.iter().position(|r| r.kind == kind).expect("row");
        app.explorer.select(&rows, i);
    };
    select(&mut app, RowKind::Profile(idb));
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(idb)).await;
    assert_eq!(app.tabs.len(), 2, "each profile got its console");
    let tab_of = |app: &App, id: ProfileId| app.tabs.iter().position(|t| t.profile == Some(id)).unwrap();
    // it-a's tab is active; open it-b's shop.users from the explorer.
    let (ta, tb) = (tab_of(&app, ida), tab_of(&app, idb));
    app.tabs.activate(ta);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(idb).is_some_and(|c| c.tree.schemas.iter().any(|s| s.name == "shop")))
        .await;
    let shop = app.conns.get(idb).unwrap().tree.schemas.iter().position(|s| s.name == "shop").unwrap();
    select(&mut app, RowKind::Node(idb, datarig_tui::widgets::tree::Node::Schema(shop)));
    key(&mut app, KeyCode::Char('l'));
    let users = |app: &App| {
        app.explorer_rows().into_iter().find(|r| match r.kind {
            RowKind::Node(id, n) => {
                id == idb
                    && app.conns.get(id).is_some_and(|c| {
                        c.tree.label(n, &app.i18n, datarig_core::engine::ObjectTerms::Tables).0 == "users"
                    })
            }
            _ => false,
        })
    };
    pump(&mut app, &mut rx, 10, |a| users(a).is_some()).await;
    let row = users(&app).unwrap();
    select(&mut app, row.kind);
    enter(&mut app);
    assert_eq!(app.tabs.active_index(), tb, "it-b's tab becomes active");
    assert_eq!(app.focus, Focus::Tree, "the focus stays in the explorer");
    pump(&mut app, &mut rx, 10, |a| cell(a, tb).is_some()).await;
    assert!(cell(&app, ta).is_none(), "nothing ran in it-a's tab");
    assert!(app.tabs.iter().nth(ta).unwrap().exec.session.is_none(), "it-a's tab never opened a session");
    assert_eq!(obs.connections(&tag).await, ["meta 2", "q 1"], "one metadata connection per profile");
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// Restart with a restored tab: nothing connects until the tab runs (or its
/// editor gets the focus); then its profile connects and the statement runs there.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_tab_connects_only_when_it_runs() {
    use datarig_tui::app::action::Action;
    let Some(url) = pg_url("a_restored_tab_connects_only_when_it_runs") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("restore{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("datarig-it-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(&url);
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let start = || {
        let mut app = App::new(&cfg, None, Lang::En);
        app.set_secret_store(store.clone() as Arc<dyn SecretStore>);
        app.set_paths(paths.clone());
        // What's new would open over the screen at launch.
        app.whats_new_paused = true;
        app.set_instance_tag(&tag);
        let (tx, rx) = unbounded_channel();
        app.start(tx, Startup::Normal);
        (app, rx)
    };
    let mut obs = Observer::open(&url).await;

    // First run: connect, write a statement in the console, quit.
    let (mut app, mut rx) = start();
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    app.tab_mut().editor = datarig_tui::widgets::editor::Editor::new("SELECT 40 + 2 AS answer");
    app.dispatch(Action::Quit);
    assert!(app.quit);
    drop(app);
    let t0 = Instant::now();
    while !obs.connections(&tag).await.is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(5), "the first run's connections did not close");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Second run: the tab is back on its profile, and nothing is connected.
    let (mut app, mut rx) = start();
    assert_eq!(app.tab().profile, Some(id));
    assert_eq!(app.tab().editor.text(), "SELECT 40 + 2 AS answer");
    assert_eq!(app.focus, Focus::Tree);
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(ev) = rx.try_recv() {
        app.on_app_event(ev);
    }
    assert!(obs.connections(&tag).await.is_empty(), "no datarig connection before the tab runs");
    assert!(app.conns.attempt().is_none() && app.overlays.prompt().is_none());
    // Run: the profile connects, then the statement runs in that tab.
    app.execute_current();
    pump(&mut app, &mut rx, 10, |a| cell(a, 0).is_some()).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("42"));
    assert_eq!(obs.connections(&tag).await, ["meta 1", "q 1"]);
    app.dispatch(Action::Quit);
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Ctrl+E` on a restored table tab of a table with more rows than a page: by default nothing
/// is held (the driver's own transaction ended with the first page), so the session is idle on
/// the server, there is no user block, the tab is connected (no `◆`), and quitting asks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_table_tab_pages_outside_any_user_transaction() {
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    use datarig_tui::app::action::Action;
    use datarig_tui::app::paging::Paging;
    use datarig_tui::widgets::tabbar::{self, State};
    let Some(url) = pg_url("a_restored_table_tab_pages_outside_any_user_transaction") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("tabletab{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("datarig-it-tabletab-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(&url);
    let id = p.id;
    let tab = TabState {
        id: workspace::new_id(),
        kind: workspace::TabKind::Table,
        script: None,
        profile: Some(id),
        cursor: (0, 0),
        top: 0,
        console: 0,
        table: Some(("analytics".into(), "events".into())),
        ddl: None,
        results: None,
        database: None,
        schema: None,
        filter: None,
        order: Vec::new(),
        limit: None,
        file: None,
        walk: None,
        hidden: None,
        invisible: None,
    };
    let ws =
        WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
    workspace::save(&dir.join("state"), &ws).unwrap();
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store.clone() as Arc<dyn SecretStore>);
    app.set_paths(paths);
    // What's new would open over the screen at launch.
    app.whats_new_paused = true;
    app.set_instance_tag(&tag);
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let mut obs = Observer::open(&url).await;
    assert!(app.tab().is_table());
    assert!(obs.connections(&tag).await.is_empty(), "restored: nothing sent");
    app.execute_current();
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.paging == Paging::Released).await;
    let state = format!("SELECT state FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'");
    assert_eq!(obs.column(&state).await, ["idle"], "the portal's own transaction ended with the page");
    let e = &app.tab().exec;
    assert!(!e.tx_open && !e.in_block && !e.user_tx() && !e.tx_at_risk(), "no transaction");
    assert_eq!(tabbar::state(&app, app.tab()), State::Connected);
    app.dispatch(Action::Quit);
    assert!(app.quit && app.overlays.confirm().is_none(), "quitting asks nothing");
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A table tab's filter the server refuses: the place PostgreSQL gives (a count of characters
/// of the statement as sent) marks the filter's text where it points, past the wide characters
/// before it; the tab keeps no rows of it. Reads an existing table, makes no object.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_error_in_a_table_filter_marks_where_it_points() {
    use datarig_core::query::{Filter, TableName};
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    use datarig_tui::app::action::Action;
    use datarig_tui::app::table_query::TableQuery;
    let Some(url) = pg_url("a_server_error_in_a_table_filter_marks_where_it_points") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("datarig-it-caret-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(&url);
    let tab = TabState {
        id: workspace::new_id(),
        kind: workspace::TabKind::Table,
        script: None,
        profile: Some(p.id),
        cursor: (0, 0),
        top: 0,
        console: 0,
        table: Some(("analytics".into(), "events".into())),
        ddl: None,
        results: None,
        database: None,
        schema: None,
        filter: None,
        order: Vec::new(),
        limit: None,
        file: None,
        walk: None,
        hidden: None,
        invisible: None,
    };
    let ws =
        WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
    workspace::save(&dir.join("state"), &ws).unwrap();
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_paths(paths);
    app.whats_new_paused = true;
    app.set_instance_tag(&format!("caret{}", std::process::id()));
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    assert!(app.tab().is_table());
    // Wide characters (three bytes each, one character) before the column that is not there.
    let filter = "event_type = '\u{30ed}\u{30b0}\u{30a4}\u{30f3}' AND nosuch = 1";
    let mut tq = TableQuery::new(TableName { database: None, schema: "analytics".into(), name: "events".into() });
    tq.draft.filter = Some(Filter { text: filter.into(), recognised: None });
    app.tab_mut().doc.table_query = Some(Box::new(tq));
    app.dispatch(Action::RunStatement);
    let failed = |a: &App| a.tab().doc.table_query.as_ref().is_some_and(|q| q.failure().is_some());
    pump(&mut app, &mut rx, 20, failed).await;
    let tq = app.tab().doc.table_query.as_ref().unwrap();
    let start = filter.find("nosuch").unwrap();
    assert_eq!(tq.failure().and_then(|f| f.at.clone()), Some(start..start + "nosuch".len()));
    assert_eq!(tq.shown, None, "no rows of it are held");
    let status = app.tab().status.as_ref().map(|n| n.render(&app.i18n).to_string()).unwrap_or_default();
    assert!(status.contains("nosuch"), "{status}");
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The rows the active tab's result holds, and whether it says the server has more.
fn held_rows(app: &App) -> (usize, bool) {
    match &app.tab().results {
        datarig_tui::app::Results::Rows(rs) => (rs.rows.len(), rs.more),
        _ => (0, false),
    }
}

/// A table tab's limit caps its rows on the server's own pages (the statement sent has no
/// `LIMIT`): a limit below a page cuts the first page; past a page, the pages read again past
/// the released portal, or fetched from a held one, stop at it, the held portal closed there.
/// Exactly the limit's rows each time. Reads an existing table, makes no object.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_tab_limit_caps_its_pages() {
    use datarig_core::policy::Policy;
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    use datarig_tui::app::action::Action;
    use datarig_tui::app::paging::Paging;
    let Some(url) = pg_url("a_table_tab_limit_caps_its_pages") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("datarig-it-limit-{}", std::process::id()));
    for (limit, hold) in [(3u64, false), (503, false), (1203, true)] {
        let _ = std::fs::remove_dir_all(&dir);
        let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
        let mut p = profile(&url);
        p.policy = hold.then(|| "it-hold".to_string());
        let tab = TabState {
            id: workspace::new_id(),
            kind: workspace::TabKind::Table,
            script: None,
            profile: Some(p.id),
            cursor: (0, 0),
            top: 0,
            console: 0,
            table: Some(("analytics".into(), "events".into())),
            ddl: None,
            results: None,
            database: None,
            schema: None,
            filter: None,
            order: Vec::new(),
            limit: Some(limit),
            file: None,
            walk: None,
            hidden: None,
            invisible: None,
        };
        let ws =
            WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
        workspace::save(&dir.join("state"), &ws).unwrap();
        let store = Arc::new(MemoryStore::new());
        store.set(&p.id.account(), &pw).unwrap();
        let mut cfg = Config { connections: vec![p], ..Config::default() };
        cfg.policies.insert("it-hold", Policy { paging: PagingMode::Hold, ..Policy::default() });
        let mut app = App::new(&cfg, None, Lang::En);
        app.set_secret_store(store as Arc<dyn SecretStore>);
        app.set_paths(paths);
        app.whats_new_paused = true;
        app.set_instance_tag(&format!("limit{}", std::process::id()));
        let (tx, mut rx) = unbounded_channel();
        app.start(tx, Startup::Normal);
        assert!(app.tab().is_table());
        app.dispatch(Action::RunStatement);
        pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 > 0).await;
        let size = app.page_size;
        if limit as usize > size {
            assert_eq!(held_rows(&app), (size, true), "{limit}");
            let open = matches!(app.tab().exec.paging, Paging::Open { .. });
            assert_eq!(open, hold, "{limit}: held only when asked");
        }
        // Page on until the result says it has no more.
        app.focus = Focus::Results;
        for _ in 0..5 {
            if !held_rows(&app).1 {
                break;
            }
            let before = held_rows(&app).0;
            press(&mut app, 'n');
            pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 > before).await;
        }
        assert_eq!(held_rows(&app), (limit as usize, false), "{limit}");
        assert_eq!(app.tab().exec.paging, Paging::None, "{limit}");
        let sent: Vec<String> = app.tab().exec.run.statements.iter().map(|s| s.sql.clone()).collect();
        assert_eq!(sent, [r#"SELECT * FROM "analytics"."events""#], "no LIMIT in the statement");
        // Nothing past the cap; the session runs the tab again.
        press(&mut app, 'n');
        assert!(idle(&app, 0));
        app.dispatch(Action::RunStatement);
        pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 > 0).await;
        drop(app);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn pg_url(test: &str) -> Option<String> {
    match std::env::var("DATARIG_TEST_PG_URL") {
        Ok(u) if !u.is_empty() => {
            pg_clean::sweep_stale(&u);
            pg_clean::hold_slot();
            Some(u)
        }
        _ => {
            if std::env::var("DATARIG_REQUIRE_PG").is_ok_and(|v| v == "1") {
                panic!("DATARIG_TEST_PG_URL must be set when DATARIG_REQUIRE_PG=1");
            }
            // Written to the real stderr handle so it is visible even with output capture.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set DATARIG_TEST_PG_URL=postgres://datarig:datarig@127.0.0.1:55432/datarig"
            );
            None
        }
    }
}

/// A system clipboard that keeps what it was given.
#[derive(Clone, Default)]
struct KeptClipboard(Arc<std::sync::Mutex<Vec<String>>>);

impl datarig_tui::clipboard::SystemClipboard for KeptClipboard {
    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(text.to_string());
        Ok(())
    }
    fn get_text(&mut self) -> Result<String, String> {
        self.0.lock().unwrap().last().cloned().ok_or_else(|| "empty".to_string())
    }
}

/// Against the real server: the key marks of a JOIN across shop.orders, users
/// and order_items come from the RowDescription and the profile's key cache, and a copy as SQL
/// INSERT of real rows (CJK, emoji, tabs, newlines, NULL, jsonb, timestamps) goes back into a
/// scratch table with exactly the same values.
#[tokio::test(flavor = "multi_thread")]
async fn key_marks_of_a_join_and_sql_insert_copies_that_run_again() {
    use datarig_tui::app::Results;
    use datarig_tui::app::action::Action;
    use datarig_tui::app::copy::{CopyFormat, CopyScope};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let Some(url) = pg_url("key_marks_of_a_join_and_sql_insert_copies_that_run_again") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let scratch = format!("public.zz_copy_{}", std::process::id());
    // Dropped last, also when an assertion fails.
    let _guard = pg_clean::TableGuard::new(&url, &[&scratch]);
    let (mut app, mut rx) = app_with(&url, &pw);
    let clip = KeptClipboard::default();
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || Ok(Box::new(c.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)));
    app.set_env_lookup(Arc::new(|_| None));
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;

    // The JOIN: every source column marked, the expression not.
    app.run(vec![
        "SELECT o.id, o.user_id, u.email, u.name, i.order_id, i.line_no, i.product_id, o.total_amount * 2 AS doubled \
         FROM shop.orders o JOIN shop.users u ON u.id = o.user_id JOIN shop.order_items i ON i.order_id = o.id \
         ORDER BY o.id, i.line_no LIMIT 5"
            .into(),
    ]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().results, Results::Rows(_)) && idle(a, 0)).await;
    app.detail.visible = false;
    let mut t = Terminal::new(TestBackend::new(200, 40)).unwrap();
    t.draw(|f| datarig_tui::screens::draw(f, &mut app)).unwrap();
    let y = app.tab().grid.header_y;
    let header: String = (0..200).map(|x| t.backend().buffer()[(x, y)].symbol().to_string()).collect();
    for want in
        ["PK id", "FK user_id", "UQ email", "│ name", "PK FK order_id", "PK line_no", "FK product_id", "│ doubled"]
    {
        assert!(header.contains(want), "{want} in {header}");
    }

    // A copy of real rows as SQL INSERT, run again into a scratch copy of the table.
    app.run(vec!["SELECT * FROM shop.users WHERE id <= 8 ORDER BY id".into()]);
    pump(&mut app, &mut rx, 10, |a| matches!(&a.tab().results, Results::Rows(rs) if rs.rows.len() == 8)).await;
    app.dispatch(Action::Copy(CopyScope::Fetched, CopyFormat::SqlInsert));
    let sql = clip.0.lock().unwrap().last().cloned().expect("copied");
    assert!(sql.starts_with("INSERT INTO \"shop\".\"users\" (\"id\", \"email\", "), "{sql}");
    // One statement per row (values may span lines: the statement splitter knows literals).
    let stmts = datarig_core::sql::split::split(&sql);
    assert_eq!(stmts.len(), 8, "{sql}");
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {scratch} (LIKE shop.users)")).unwrap();
    for st in &stmts {
        let insert = st.body(&sql).replacen("\"shop\".\"users\"", &scratch, 1);
        pg_clean::run_fresh(&url, &insert).unwrap_or_else(|e| panic!("{e}: {insert}"));
    }
    let same = format!(
        "DO $$ BEGIN IF EXISTS (SELECT * FROM shop.users WHERE id <= 8 EXCEPT ALL SELECT * FROM {scratch}) \
         OR EXISTS (SELECT * FROM {scratch} EXCEPT ALL SELECT * FROM shop.users WHERE id <= 8) \
         THEN RAISE EXCEPTION 'the copied rows differ'; END IF; END $$"
    );
    pg_clean::run_fresh(&url, &same).expect("the INSERTs give back the same rows");
    app.dispatch(Action::Quit);
}

/// Connect a new app to `url`, wait for its key cache, run `select` and copy the result as
/// SQL INSERT; the copied text.
async fn copy_as_sql(url: &str, select: &str) -> String {
    copy_as(url, select, datarig_tui::app::copy::CopyFormat::SqlInsert).await
}

/// [`copy_as_sql`] in `format`: every fetched row.
async fn copy_as(url: &str, select: &str, format: datarig_tui::app::copy::CopyFormat) -> String {
    use datarig_tui::app::Results;
    use datarig_tui::app::action::Action;
    use datarig_tui::app::copy::CopyScope;
    let pw = datarig_core::profile::dsn::parse(url).unwrap().password.unwrap_or_default();
    let (mut app, mut rx) = app_with(url, &pw);
    let clip = KeptClipboard::default();
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || Ok(Box::new(c.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)));
    app.set_env_lookup(Arc::new(|_| None));
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    app.run(vec![select.into()]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().results, Results::Rows(_)) && idle(a, 0)).await;
    app.dispatch(Action::Copy(CopyScope::Fetched, format));
    let sql = clip.0.lock().unwrap().last().cloned();
    let notices = format!("{:?} {:?}", app.notices, app.transient);
    app.dispatch(Action::Quit);
    sql.unwrap_or_else(|| panic!("nothing copied: {notices}"))
}

/// Run each statement of `sql` (INSERTs into `from`) against `into` instead.
fn insert_into(url: &str, sql: &str, from: &str, into: &str) {
    let stmts = datarig_core::sql::split::split(sql);
    assert!(!stmts.is_empty(), "{sql}");
    for st in &stmts {
        let insert = st.body(sql).replacen(from, into, 1);
        pg_clean::run_fresh(url, &insert).unwrap_or_else(|e| panic!("{e}: {insert}"));
    }
}

/// Fails unless tables `a` and `b` hold the same rows, compared as text (so types without an
/// equality operator compare too), with EXCEPT ALL both ways. (The row aliases must not be
/// column names: a column shadows a row alias of the same name.)
fn same_rows(url: &str, a: &str, b: &str) {
    let same = format!(
        "DO $$ BEGIN IF EXISTS (SELECT zz_row_a::text FROM {a} zz_row_a EXCEPT ALL SELECT zz_row_b::text FROM {b} zz_row_b) \
         OR EXISTS (SELECT zz_row_b::text FROM {b} zz_row_b EXCEPT ALL SELECT zz_row_a::text FROM {a} zz_row_a) \
         THEN RAISE EXCEPTION 'the copied rows differ'; END IF; END $$"
    );
    pg_clean::run_fresh(url, &same).unwrap_or_else(|e| panic!("{a} and {b} differ: {e}"));
}

/// A copy as SQL INSERT leaves out `GENERATED ALWAYS AS (…) STORED` columns (the server
/// computes them again) and keeps `GENERATED ALWAYS AS IDENTITY` values with OVERRIDING SYSTEM
/// VALUE, so the INSERTs run and give back the same rows.
#[tokio::test(flavor = "multi_thread")]
async fn sql_insert_of_generated_and_identity_columns_runs_again() {
    let Some(url) = pg_url("sql_insert_of_generated_and_identity_columns_runs_again") else { return };
    let pid = std::process::id();
    let (src, back) = (format!("public.zz_gen_{pid}"), format!("public.zz_gen_back_{pid}"));
    let _guard = pg_clean::TableGuard::new(&url, &[&src, &back]);
    pg_clean::run_fresh(
        &url,
        &format!(
            "CREATE TABLE {src} (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n int, \
             twice int GENERATED ALWAYS AS (n * 2) STORED, d int GENERATED BY DEFAULT AS IDENTITY)"
        ),
    )
    .unwrap();
    pg_clean::run_fresh(&url, &format!("INSERT INTO {src} (n) VALUES (1), (NULL), (30)")).unwrap();
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {back} (LIKE {src} INCLUDING GENERATED INCLUDING IDENTITY)"))
        .unwrap();
    let sql = copy_as_sql(&url, &format!("SELECT * FROM {src} ORDER BY id")).await;
    let table = format!("\"public\".\"zz_gen_{pid}\"");
    assert!(
        sql.starts_with(&format!(
            "INSERT INTO {table} (\"id\", \"n\", \"d\") OVERRIDING SYSTEM VALUE VALUES (1, 1, 1);"
        )),
        "{sql}"
    );
    insert_into(&url, &sql, &table, &back);
    same_rows(&url, &src, &back);
}

/// A scratch schema of its own, dropped with everything in it when the guard goes (also when
/// an assertion fails).
struct SchemaGuard {
    url: String,
    schema: String,
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema);
        if let Err(e) = pg_clean::run_fresh(&self.url, &sql) {
            let _ = writeln!(std::io::stderr(), "warning: {sql}: {e}");
        }
    }
}

/// Types the driver used to decode wrong (bit strings, ranges, multiranges, geometry, text
/// search, network, money, `"char"`, infinity and BC dates, enums, composites, …): a copy as SQL
/// INSERT of one column of each runs again into a copy of the table and gives back the same
/// rows (compared as text with EXCEPT ALL both ways).
#[tokio::test(flavor = "multi_thread")]
async fn sql_insert_of_every_type_round_trips() {
    let Some(url) = pg_url("sql_insert_of_every_type_round_trips") else { return };
    let schema = format!("zz_types_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    let setup = format!(
        "CREATE SCHEMA {schema}; \
         CREATE TYPE {schema}.mood AS ENUM ('sad', 'ok', 'happy'); \
         CREATE TYPE {schema}.pair AS (a int, b text); \
         CREATE TABLE {schema}.t (n int PRIMARY KEY, bit4 bit(4), vb varbit, i4r int4range, i8r int8range, \
           nr numrange, tsr tsrange, tstzr tstzrange, dr daterange, i4mr int4multirange, dmr datemultirange, \
           pt point, ln line, ls lseg, bx box, ci circle, pg polygon, pa path, tv tsvector, tq tsquery, \
           ip inet, cd cidr, mac macaddr, mac8 macaddr8, mo money, ch \"char\", d date, ts timestamp, \
           tstz timestamptz, iv interval, f4 real, f8 double precision, nu numeric, lsn pg_lsn, jp jsonpath, \
           rc regclass, x xml, u uuid, ba bytea, mood {schema}.mood, pr {schema}.pair, bits bit(2)[], \
           ranges int4range[], pts point[], grid int[][], words text[][], based int[], cube int8[][][]); \
         INSERT INTO {schema}.t VALUES \
          (1, B'1010', B'1', '[1,5)', '(,10]', '[1.5,2.25]', '[2024-01-01 10:00,2024-01-02)', \
           '[2024-01-01 10:00+09,)', '[2024-01-01,2024-02-01)', '{{[1,3),[5,7)}}', '{{[2024-01-01,2024-01-05)}}', \
           '(1.5,-2)', '{{1,-1,0}}', '[(0,0),(1,1)]', '(2,2),(0,0)', '<(1,1),0.5>', '((0,0),(1,0),(1,1))', \
           '[(0,0),(1,1),(2,0)]', 'a fat cat:2A sat & rat', 'fat & !(rat | cat)', '192.168.0.1/24', '10.0.0.0/8', \
           '08:00:2b:01:02:03', '08:00:2b:01:02:03:04:05', 1234.56, 'x', '2024-02-29', '2024-02-29 23:59:59.999999', \
           '2024-02-29 23:59:59.5+05:30', '1 year -2 mons 3 days -04:05:06.5', 0.1, 1.7976931348623157e308, \
           1234567890123456789012345678901234567890.123456789, '16/B374D848', '$.a[*] ? (@ > 1)', 'pg_class', \
           '<a b=\"1\">x &lt;y&gt;</a>', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '\\x00ff10', 'happy', \
           ROW(1, 'a \"q\", b'), '{{10,01}}', '{{\"[1,2)\",empty}}', ARRAY['(1,2)'::point, NULL], '{{{{1,2}},{{3,NULL}}}}', \
           '{{{{\"a b\",\"q\\\"uote\"}},{{\"back\\\\slash\",NULL}},{{\"NULL\",\"\"}}}}', '[0:1]={{7,8}}', \
           '{{{{{{1}},{{2}}}},{{{{3}},{{4}}}}}}'), \
          (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
           NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
           NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
          (3, B'0000', B'', 'empty', '[-9223372036854775808,0)', '(,)', '(-infinity,infinity)', 'empty', \
           '[0044-03-15 BC,0001-01-01)', '{{}}', '{{}}', '(0,0)', '{{0,1,0}}', '[(0,0),(0,0)]', '(0,0),(0,0)', \
           '<(0,0),0>', '((0,0))', '((0,0),(1,1))', '', '!a', '::1', '::/0', '00:00:00:00:00:00', \
           'ff:ff:ff:ff:ff:ff:ff:ff', -0.01, ' ', '0044-03-15 BC', '-infinity', 'infinity', '-infinity', \
           'NaN', '-Infinity', 'NaN', '0/0', '$', '-', '<empty/>', '00000000-0000-0000-0000-000000000000', '\\x', \
           'sad', ROW(NULL, ''), '{{}}', '{{}}', '{{}}', '{{}}', '{{}}', '[-1:-1]={{0}}', '{{}}'), \
          (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, \
           NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, '\\\\', '0001-01-01 BC', '0001-01-01 00:00:00 BC', \
           '0001-01-01 00:00:00+00 BC', 'infinity', 'Infinity', '-0', 'Infinity', NULL, NULL, NULL, NULL, NULL, \
           NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
    );
    for st in setup.split("; ") {
        pg_clean::run_fresh(&url, st).unwrap_or_else(|e| panic!("{e}: {st}"));
    }
    let back = format!("{schema}.back");
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {back} (LIKE {schema}.t)")).unwrap();
    let sql = copy_as_sql(&url, &format!("SELECT * FROM {schema}.t ORDER BY n")).await;
    assert!(!sql.contains('\0'), "no raw binary: {sql}");
    insert_into(&url, &sql, &format!("\"{schema}\".\"t\""), &back);
    same_rows(&url, &format!("{schema}.t"), &back);
}

/// A table created in the app gets into the key cache without a manual refresh, so its rows
/// copy as SQL INSERT for that table (not the `<table>` placeholder).
#[tokio::test(flavor = "multi_thread")]
async fn a_table_created_in_the_app_is_known_to_sql_insert_copies() {
    use datarig_tui::app::Results;
    use datarig_tui::app::action::Action;
    use datarig_tui::app::copy::{CopyFormat, CopyScope};
    let Some(url) = pg_url("a_table_created_in_the_app_is_known_to_sql_insert_copies") else { return };
    let schema = format!("zz_ddl_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let (mut app, mut rx) = app_with(&url, &pw);
    let clip = KeptClipboard::default();
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || Ok(Box::new(c.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)));
    app.set_env_lookup(Arc::new(|_| None));
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.t (id int PRIMARY KEY, v text)"),
        format!("INSERT INTO {schema}.t VALUES (1, 'a')"),
    ] {
        app.run(vec![sql]);
        pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    }
    let known = |a: &App| {
        a.conns.get(id).and_then(|c| c.keys.catalog()).is_some_and(|k| k.marks_by_name(&schema, "t", "id").pk)
    };
    pump(&mut app, &mut rx, 10, known).await;
    app.run(vec![format!("SELECT * FROM {schema}.t")]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().results, Results::Rows(_)) && idle(a, 0)).await;
    app.dispatch(Action::Copy(CopyScope::Fetched, CopyFormat::SqlInsert));
    let sql = clip.0.lock().unwrap().last().cloned().expect("copied");
    assert_eq!(sql, format!("INSERT INTO \"{schema}\".\"t\" (\"id\", \"v\") VALUES (1, 'a');"));
    app.dispatch(Action::Quit);
}

/// Type `:text` Enter in the app's command line.
fn command(app: &mut App, text: &str) {
    for c in std::iter::once(':').chain(text.chars()) {
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)));
    }
    enter(app);
}

/// SQL INSERT copies against a real server: the RowDescription names the CTE's table for every
/// column of a CTE self-join, so only the allowlist keeps it from becoming INSERTs of rows that
/// never existed; views, set operations, subqueries and grouping are refused too; a plain
/// single-table SELECT (also `SELECT status FROM status`) is copied; `:copy insert` copies into
/// the table the user names and warns when the rows are not that table's own.
#[tokio::test(flavor = "multi_thread")]
async fn sql_insert_copies_only_one_tables_rows() {
    use datarig_tui::app::Results;
    let Some(url) = pg_url("sql_insert_copies_only_one_tables_rows") else { return };
    let schema = format!("zz_allow_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    for st in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.tree (id int PRIMARY KEY, parent int, name text)"),
        format!("INSERT INTO {schema}.tree VALUES (1, NULL, 'root'), (2, 1, 'child'), (3, 2, 'grand')"),
        format!("CREATE TABLE {schema}.status (status text)"),
        format!("INSERT INTO {schema}.status VALUES ('open')"),
        format!("CREATE VIEW {schema}.leaves AS SELECT id, name FROM {schema}.tree WHERE id > 1"),
        format!("CREATE TABLE {schema}.back (LIKE {schema}.tree)"),
    ] {
        pg_clean::run_fresh(&url, &st).unwrap_or_else(|e| panic!("{e}: {st}"));
    }
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let (mut app, mut rx) = app_with(&url, &pw);
    let clip = KeptClipboard::default();
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || Ok(Box::new(c.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)));
    app.set_env_lookup(Arc::new(|_| None));
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    let copied = |clip: &KeptClipboard| clip.0.lock().unwrap().len();
    // Run `select`, then `copy`; what was copied (if anything) and the notice.
    async fn copy(
        app: &mut App,
        rx: &mut UnboundedReceiver<AppEvent>,
        clip: &KeptClipboard,
        select: &str,
        cmd: &str,
    ) -> (Option<String>, String) {
        let before = clip.0.lock().unwrap().len();
        app.run(vec![select.to_string()]);
        pump(app, rx, 10, |a| matches!(a.tab().results, Results::Rows(_)) && idle(a, 0)).await;
        app.focus = Focus::Results;
        command(app, cmd);
        let texts = clip.0.lock().unwrap();
        let text = (texts.len() > before).then(|| texts.last().cloned().unwrap_or_default());
        let notice = app.transient.as_ref().map(|(n, _)| n.render(&app.i18n).to_string()).unwrap_or_default();
        (text, notice)
    }
    let q = |t: &str| format!("\"{schema}\".\"{t}\"");

    // The repro: before the allowlist this became INSERTs of (2, 'root') and (3, 'child').
    let cte = format!(
        "WITH x AS (SELECT * FROM {schema}.tree) SELECT a.id, b.name FROM x a JOIN x b ON a.parent = b.id ORDER BY a.id"
    );
    let (text, notice) = copy(&mut app, &mut rx, &clip, &cte, "copy sql").await;
    assert_eq!(text, None, "{notice}");
    assert!(notice.starts_with("Not copied as INSERT: it uses WITH"), "{notice}");
    assert!(notice.ends_with(":copy insert <schema.table>"), "{notice}");
    for (select, want) in [
        (format!("SELECT id, name FROM {schema}.leaves"), "it reads a view, not a table"),
        (
            format!("SELECT id, name FROM {schema}.tree UNION ALL SELECT id, name FROM {schema}.tree"),
            "it combines results",
        ),
        (format!("SELECT id, name FROM (SELECT * FROM {schema}.tree) t"), "it has a subquery"),
        (format!("SELECT parent FROM {schema}.tree GROUP BY parent"), "it groups rows"),
        (format!("SELECT id, count(*) OVER () FROM {schema}.tree"), "it uses a window function"),
        (format!("SELECT t.id, g FROM {schema}.tree t, LATERAL generate_series(1, 2) g"), "FROM names no plain table"),
        ("VALUES (1, 'x')".to_string(), "the statement is not a single SELECT"),
        (
            format!("SELECT a.id, b.name FROM {schema}.tree a JOIN {schema}.tree b ON a.parent = b.id"),
            "more than one table",
        ),
    ] {
        let (text, notice) = copy(&mut app, &mut rx, &clip, &select, "copy sql").await;
        assert_eq!(text, None, "{select}: {notice}");
        assert!(notice.contains(want), "{select}: {notice}");
    }
    // Allowed: one plain table, with WHERE, ORDER BY and LIMIT; a table named like its column.
    let simple = format!("SELECT id, name FROM {schema}.tree t WHERE t.id > 1 ORDER BY id DESC LIMIT 5");
    let (text, notice) = copy(&mut app, &mut rx, &clip, &simple, "copy sql").await;
    assert_eq!(
        text.as_deref(),
        Some(format!("INSERT INTO {} (\"id\", \"name\") VALUES (3, 'grand');\nINSERT INTO {} (\"id\", \"name\") VALUES (2, 'child');", q("tree"), q("tree")).as_str()),
        "{notice}"
    );
    app.run(vec![format!("SET search_path = {schema}")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let (text, notice) = copy(&mut app, &mut rx, &clip, "SELECT status FROM status", "copy sql").await;
    assert_eq!(text, Some(format!("INSERT INTO {} (\"status\") VALUES ('open');", q("status"))), "{notice}");

    // `:copy insert`: the CTE's rows into a table the user names, with a warning.
    let (text, notice) = copy(&mut app, &mut rx, &clip, &cte, &format!("copy insert {schema}.back")).await;
    let text = text.unwrap_or_else(|| panic!("copied: {notice}"));
    assert_eq!(notice, format!("The rows are copied as-is; they may not exist in {}", q("back")));
    insert_into(&url, &text, &q("back"), &format!("{schema}.back"));
    // The rows went in as they were shown: they are not rows of tree.
    pg_clean::run_fresh(
        &url,
        &format!(
            "DO $$ BEGIN IF (SELECT count(*) FROM {schema}.back) <> 2 \
             OR EXISTS (SELECT id, name FROM {schema}.back INTERSECT SELECT id, name FROM {schema}.tree) \
             THEN RAISE EXCEPTION 'unexpected rows'; END IF; END $$"
        ),
    )
    .expect("two rows that are not rows of tree");
    // Its errors: nothing copied.
    let n = copied(&clip);
    for (cmd, want) in [
        (format!("copy insert {schema}.nope"), "no table"),
        (format!("copy insert {schema}.status"), "has no column “id”"),
    ] {
        let (text, notice) = copy(&mut app, &mut rx, &clip, &cte, &cmd).await;
        assert_eq!(text, None, "{cmd}: {notice}");
        assert!(notice.contains(want), "{cmd}: {notice}");
    }
    assert_eq!(copied(&clip), n);
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// A result paged past the window of rows kept in memory: the rows spill to
/// a private file, every row copies back from it exactly, and the file goes away with the app.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_paged_past_the_window_spills_and_copies_every_row() {
    use datarig_tui::app::Results;
    let Some(url) = pg_url("a_result_paged_past_the_window_spills_and_copies_every_row") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let state = std::env::temp_dir().join(format!("datarig-it-spill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let p = profile(&url);
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], result_window_rows: 1_000, ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_paths(datarig_core::paths::Paths { data: None, state: Some(state.clone()) });
    // What's new would open over the screen at launch.
    app.whats_new_paused = true;
    let clip = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || {
        Ok(Box::new(Recorder(c.clone())) as Box<dyn datarig_tui::clipboard::SystemClipboard>)
    }));
    app.set_env_lookup(Arc::new(|_: &str| None));
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    app.run(vec!["SELECT id, event_type, payload FROM analytics.events WHERE id <= 4321 ORDER BY id".into()]);
    pump(&mut app, &mut rx, 10, |a| matches!(a.tab().results, Results::Rows(_))).await;
    app.focus = datarig_tui::app::Focus::Results;
    let len = |a: &App| match &a.tab().results {
        Results::Rows(rs) => (rs.rows.len(), rs.more),
        _ => (0, false),
    };
    // The next page, page after page (pages are explicit).
    while len(&app).1 {
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        pump(&mut app, &mut rx, 10, |a| a.tab().exec.running.is_none()).await;
    }
    assert_eq!(len(&app).0, 4_321);
    let Results::Rows(rs) = &app.tab().results else { panic!() };
    assert!(rs.rows.resident().len() <= 1_000, "{:?}", rs.rows.resident());
    let file = rs.rows.spill_path().expect("spilled").to_path_buf();
    assert!(file.starts_with(state.join("spill")));
    // Copy every row as TSV (id column only is checked in full; every line has three cells).
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)));
    for ch in "copy tsv_header".chars() {
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)));
    }
    enter(&mut app);
    let text = clip.lock().unwrap().last().cloned().expect("copied");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4_322, "header and every row");
    for (i, l) in lines.iter().skip(1).enumerate() {
        assert_eq!(l.split('\t').next(), Some((i + 1).to_string().as_str()), "line {i}: {l}");
    }
    drop(app);
    assert!(!file.exists(), "the spill file goes with the app");
    let _ = std::fs::remove_dir_all(&state);
}

/// A system clipboard that records what it is given.
struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl datarig_tui::clipboard::SystemClipboard for Recorder {
    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(text.to_string());
        Ok(())
    }
    fn get_text(&mut self) -> Result<String, String> {
        self.0.lock().unwrap().last().cloned().ok_or_else(|| "empty".to_string())
    }
}

/// A selection of several statements runs them one after the other in the
/// tab's session. The first failure stops the run and is named; the statements after it never
/// run. A cancel while one runs stops it and the rest. All well, the last one's rows show.
#[tokio::test(flavor = "multi_thread")]
async fn several_statements_run_in_order_and_stop_at_a_failure_or_a_cancel() {
    use datarig_tui::app::Results;
    use datarig_tui::app::runlog::StatementOutcome;
    let Some(url) = pg_url("several_statements_run_in_order_and_stop_at_a_failure_or_a_cancel") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let table = format!("public.zz_runs_{}", std::process::id());
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    let (mut app, mut rx) = app_with(&url, &pw);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    let run = |app: &mut App, sql: Vec<String>| app.run(sql);
    run(&mut app, vec![format!("CREATE TABLE {table} (a int4)")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;

    let insert = |v: i32| format!("INSERT INTO {table} VALUES ({v})");
    run(&mut app, vec![insert(1), "SELECT 1/0".into(), insert(2)]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let outcomes: Vec<_> = app.tab().exec.run.statements.iter().map(|s| s.outcome.clone()).collect();
    assert!(
        matches!(&outcomes[..], [StatementOutcome::Affected(1), StatementOutcome::Failed(e), StatementOutcome::NotRun] if e.contains("division by zero")),
        "{outcomes:?}"
    );
    let status = app.status.as_ref().map(|n| n.render(&app.i18n).to_string()).unwrap_or_default();
    assert!(status.starts_with("Statement 2 of 3 failed (SELECT 1/0): ERROR: division by zero"), "{status}");

    // Cancelled while the second statement sleeps: it stops, the third never runs.
    run(&mut app, vec![insert(3), "SELECT pg_sleep(30)".into(), insert(4)]);
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.run.running() == Some(1)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    app.cancel();
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let outcomes: Vec<_> = app.tab().exec.run.statements.iter().map(|s| s.outcome.clone()).collect();
    assert_eq!(outcomes, [StatementOutcome::Affected(1), StatementOutcome::Cancelled, StatementOutcome::NotRun]);

    // All well: the last statement's rows are the result.
    run(&mut app, vec![insert(5), format!("SELECT a FROM {table} ORDER BY a")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let Results::Rows(rs) = &app.tab().results else { panic!("rows") };
    let values: Vec<String> = (0..rs.rows.len())
        .filter_map(|r| match rs.cell(r, 0) {
            datarig_tui::widgets::grid::CellRef::Here(c) => c.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(values, ["1", "3", "5"], "2 and 4 never ran");
}

/// Copies as SQL INSERT and UPDATE of real rows (a composite primary key,
/// CJK, emoji, quotes, newlines, NULL, jsonb) run again against scratch tables and give back
/// the same rows (EXCEPT ALL both ways), and an IN list used in a real `WHERE … IN` finds the
/// same rows.
#[tokio::test(flavor = "multi_thread")]
async fn insert_update_and_in_copies_run_again() {
    use datarig_tui::app::copy::CopyFormat;
    let Some(url) = pg_url("insert_update_and_in_copies_run_again") else { return };
    let pid = std::process::id();
    let (src, ins, upd, found, want) = (
        format!("public.zz_rt_{pid}"),
        format!("public.zz_rt_ins_{pid}"),
        format!("public.zz_rt_upd_{pid}"),
        format!("public.zz_rt_in_{pid}"),
        format!("public.zz_rt_want_{pid}"),
    );
    let _guard = pg_clean::TableGuard::new(&url, &[&src, &ins, &upd, &found, &want]);
    pg_clean::run_fresh(
        &url,
        &format!("CREATE TABLE {src} (id int, k text, name text, note text, j jsonb, n numeric, PRIMARY KEY (id, k))"),
    )
    .unwrap();
    pg_clean::run_fresh(
        &url,
        &format!(
            "INSERT INTO {src} VALUES \
             (1, 'a', '陳大文 🐘', 'it''s \"quoted\"', '{{\"x\": [1, 2]}}', 12345678901234567890.25), \
             (1, 'b', 'O''Reilly', E'two\\nlines\\ttab', NULL, -0.5), \
             (2, '漢', '', NULL, '[]', NULL), \
             (3, 'z', 'NULL', '<b>&amp;</b>', 'null', 0)"
        ),
    )
    .unwrap();
    let table = format!("\"public\".\"zz_rt_{pid}\"");
    let select = format!("SELECT * FROM {src} ORDER BY id, k");

    // INSERT into an empty copy of the table.
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {ins} (LIKE {src} INCLUDING ALL)")).unwrap();
    let sql = copy_as(&url, &select, CopyFormat::SqlInsert).await;
    insert_into(&url, &sql, &table, &ins);
    same_rows(&url, &src, &ins);

    // UPDATE a copy whose other columns are all different: the keys find the rows, the rest
    // is set back.
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {upd} (LIKE {src} INCLUDING ALL)")).unwrap();
    pg_clean::run_fresh(&url, &format!("INSERT INTO {upd} SELECT id, k, 'x', 'y', '{{}}', 7 FROM {src}")).unwrap();
    let sql = copy_as(&url, &select, CopyFormat::SqlUpdate).await;
    assert!(sql.starts_with(&format!("UPDATE {table} SET \"name\" = '陳大文 🐘', ")), "{sql}");
    assert!(sql.contains("WHERE \"id\" = 1 AND \"k\" = 'a';") && !sql.contains("IS NULL"), "{sql}");
    insert_into(&url, &sql, &table, &upd);
    same_rows(&url, &src, &upd);

    // IN lists of a text and of a number column, in a real WHERE.
    for (column, format) in [("name", CopyFormat::SqlIn), ("n", CopyFormat::SqlIn)] {
        let list = copy_as(&url, &format!("SELECT {column} FROM {src} ORDER BY id, k"), format).await;
        for t in [&found, &want] {
            pg_clean::run_fresh(&url, &format!("DROP TABLE IF EXISTS {t}")).unwrap();
        }
        let query = format!("CREATE TABLE {found} AS SELECT * FROM {src} WHERE {column} IN {list}");
        pg_clean::run_fresh(&url, &query).unwrap_or_else(|e| panic!("{e}: {query}"));
        let all = format!("CREATE TABLE {want} AS SELECT * FROM {src} WHERE {column} IS NOT NULL");
        pg_clean::run_fresh(&url, &all).unwrap();
        same_rows(&url, &found, &want);
    }
}

// ── safety ────────────────────────────────────────────────

/// A connected app on the test database whose profile has policy `policy` (from `cfg`).
async fn safety_app(url: &str, tag: &str, policy: Option<&str>) -> (App, UnboundedReceiver<AppEvent>) {
    use datarig_core::policy::Policy;
    let pw = datarig_core::profile::dsn::parse(url).unwrap().password.unwrap_or_default();
    let mut p = profile(url);
    p.policy = policy.map(str::to_string);
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let mut cfg = Config { connections: vec![p], ..Config::default() };
    cfg.policies.insert("it-ro", Policy { read_only: true, ..Policy::default() });
    cfg.policies.insert("it-hold", Policy { paging: PagingMode::Hold, ..Policy::default() });
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_instance_tag(tag);
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    (app, rx)
}

/// Run `sql` in the active tab and wait until it ended; `answer` answers a run confirmation.
async fn run_and_wait(app: &mut App, rx: &mut UnboundedReceiver<AppEvent>, sql: &str, answer: Option<char>) {
    app.run(vec![sql.to_string()]);
    if let Some(key) = answer {
        assert!(app.overlays.run_confirm().is_some(), "{sql} asks first");
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)));
    }
    pump(app, rx, 10, |a| idle(a, 0)).await;
}

/// EXPLAIN ANALYZE of a DELETE of every row asks first (it does run), then keeps nothing:
/// outside a transaction, and inside the user's transaction, whose own uncommitted change
/// stays.
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_delete_asks_and_leaves_the_rows() {
    use datarig_i18n::Label;
    let Some(url) = pg_url("explain_analyze_delete_asks_and_leaves_the_rows") else { return };
    let tag = format!("safe{}", std::process::id());
    let table = format!("public.it_safe_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 3) AS x")).unwrap();
    let mut obs = Observer::open(&url).await;
    let count = format!("SELECT count(*) FROM {table}");
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    let explain = format!("EXPLAIN ANALYZE DELETE FROM {table}");
    // Cancelled at the question: nothing ran.
    app.run(vec![explain.clone()]);
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.tab().exec.running.is_none() && app.overlays.run_confirm().is_none());
    // Confirmed: it runs, the plan comes, the rows stay.
    run_and_wait(&mut app, &mut rx, &explain, Some('y')).await;
    assert!(matches!(app.tab().results, datarig_tui::app::Results::Rows(_)), "the plan");
    assert_eq!(app.status.as_ref().map(|n| n.msg.clone()), Some(Label::SafetyExplainRolledBack.into()));
    assert_eq!(obs.column(&count).await, ["3"]);
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    // Inside the user's transaction: its insert stays, the delete does not, the block goes on.
    run_and_wait(&mut app, &mut rx, "BEGIN", None).await;
    run_and_wait(&mut app, &mut rx, &format!("INSERT INTO {table} VALUES (100)"), None).await;
    run_and_wait(&mut app, &mut rx, &explain, Some('y')).await;
    run_and_wait(&mut app, &mut rx, &count, None).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("4"), "the insert stays, the delete does not");
    assert!(app.tab().exec.tx_open, "the user's transaction is still open");
    assert_eq!(obs.column(&count).await, ["3"], "uncommitted");
    run_and_wait(&mut app, &mut rx, "COMMIT", None).await;
    assert_eq!(obs.column(&count).await, ["4"], "the user's own change is committed");
}

/// The explain actions on a real server: `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` of an
/// INSERT (with a trigger that writes elsewhere) runs, shows its measured plan in the Plan tab,
/// and keeps nothing: neither the rows nor what the trigger wrote. A plain EXPLAIN only plans.
#[tokio::test(flavor = "multi_thread")]
async fn explain_analyze_of_an_insert_shows_its_plan_and_is_rolled_back() {
    use datarig_i18n::Label;
    use datarig_tui::app::action::Action;
    use datarig_tui::app::tabs::ResultView;
    let Some(url) = pg_url("explain_analyze_of_an_insert_shows_its_plan_and_is_rolled_back") else { return };
    let tag = format!("plan{}", std::process::id());
    let (table, audit) = (format!("public.it_plan_{tag}"), format!("public.it_plan_audit_{tag}"));
    let function = format!("public.it_plan_fn_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table, &audit]);
    // Dropped first (with its trigger), also when an assertion fails.
    struct DropFunction(String, String);
    impl Drop for DropFunction {
        fn drop(&mut self) {
            let _ = pg_clean::run_fresh(&self.0, &format!("DROP FUNCTION IF EXISTS {}() CASCADE", self.1));
        }
    }
    let _function = DropFunction(url.clone(), function.clone());
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 3) AS x")).unwrap();
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {audit} (x int)")).unwrap();
    pg_clean::run_fresh(
        &url,
        &format!(
            "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO {audit} VALUES (NEW.x); RETURN NEW; END $$"
        ),
    )
    .unwrap();
    pg_clean::run_fresh(
        &url,
        &format!("CREATE TRIGGER it_plan_trigger AFTER INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION {function}()"),
    )
    .unwrap();
    let mut obs = Observer::open(&url).await;
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    app.tab_mut().editor =
        datarig_tui::widgets::editor::Editor::new(&format!("INSERT INTO {table} SELECT generate_series(10, 14);"));
    app.dispatch(Action::Explain(true));
    assert!(app.overlays.run_confirm().is_none(), "an INSERT does not ask under the default policy");
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let t = app.tab();
    assert_eq!(t.exec.view, ResultView::Plan, "{:?}", app.status);
    let plan = &t.exec.plan.as_ref().expect("a plan").plan;
    assert_eq!(plan.nodes[0].op, "Insert");
    assert!(plan.analyzed && plan.execution_ms.is_some());
    assert!(plan.nodes[0].actual.is_some_and(|a| a.loops == 1.0));
    assert_eq!(plan.triggers.len(), 1, "{:?}", plan.footer);
    assert_eq!(plan.triggers[0].calls, 5.0);
    assert_eq!(app.status.as_ref().map(|n| n.msg.clone()), Some(Label::SafetyExplainRolledBack.into()));
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    assert_eq!(obs.column(&format!("SELECT count(*) FROM {table}")).await, ["3"], "rolled back");
    assert_eq!(obs.column(&format!("SELECT count(*) FROM {audit}")).await, ["0"], "the trigger's write too");
    // A plain EXPLAIN plans only: estimates.
    app.dispatch(Action::Explain(false));
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let plan = &app.tab().exec.plan.as_ref().expect("a plan").plan;
    assert!(!plan.analyzed && plan.nodes[0].cost.is_some());
    assert_eq!(plan.measure(), datarig_core::sql::plan::Measure::Cost);
}

/// View as plan on a real server: a text `EXPLAIN` asked again as JSON keeps its options
/// (VERBOSE's output lists, COSTS off, ANALYZE with TIMING off, BUFFERS; the legacy
/// `EXPLAIN ANALYZE VERBOSE` form too), and a write under ANALYZE, run again, is rolled back.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_explain_viewed_as_a_plan_keeps_its_options() {
    use datarig_tui::app::tabs::ResultView;
    let Some(url) = pg_url("a_text_explain_viewed_as_a_plan_keeps_its_options") else { return };
    let tag = format!("asplan{}", std::process::id());
    let table = format!("public.it_asplan_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 3) AS x")).unwrap();
    let mut obs = Observer::open(&url).await;
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    // Run the text EXPLAIN `sql`, then view it as a plan (`y`: the ANALYZE question).
    async fn as_plan(app: &mut App, rx: &mut UnboundedReceiver<AppEvent>, sql: &str, analyze: bool) {
        run_and_wait(app, rx, sql, None).await;
        assert_eq!(app.tab().exec.view, ResultView::Rows, "{sql}: a text plan stays rows ({:?})", app.status);
        assert!(app.text_plan_hint().is_some(), "{sql}: the hint");
        app.focus = Focus::Results;
        press(app, 'P');
        if analyze {
            assert!(app.overlays.confirm().is_some(), "{sql}: ANALYZE asks");
            press(app, 'y');
        }
        // Without a question the server is asked the allowlist's question first, then it runs.
        pump(app, rx, 10, |a| idle(a, 0) && a.tab().exec.view == ResultView::Plan).await;
        assert_eq!(app.tab().exec.view, ResultView::Plan, "{sql}: {:?}", app.status);
    }
    let plan = |app: &App| app.tab().exec.plan.as_ref().expect("a plan").plan.clone();
    let has = |p: &datarig_core::sql::plan::Plan, key: &str| {
        p.nodes.iter().any(|n| n.properties.iter().any(|(k, _)| k == key))
    };
    as_plan(
        &mut app,
        &mut rx,
        &format!(
            "EXPLAIN (ANALYZE, VERBOSE, COSTS off, TIMING off, BUFFERS, FORMAT YAML) SELECT x FROM {table} WHERE x > 1"
        ),
        true,
    )
    .await;
    let p = plan(&app);
    assert!(p.analyzed && !p.timed, "measured, without times");
    assert!(p.nodes.iter().all(|n| n.cost.is_none()), "COSTS off");
    assert!(has(&p, "Output"), "VERBOSE: {:?}", p.nodes[0].properties);
    assert!(p.buffers().is_some(), "BUFFERS");
    // The legacy form, and a plain EXPLAIN that only plans (no question).
    as_plan(&mut app, &mut rx, &format!("explain analyze verbose SELECT x FROM {table}"), true).await;
    let p = plan(&app);
    assert!(p.analyzed && p.timed && has(&p, "Output"));
    as_plan(&mut app, &mut rx, &format!("EXPLAIN SELECT x FROM {table}"), false).await;
    let p = plan(&app);
    assert!(!p.analyzed && p.nodes[0].cost.is_some());
    // A view: its text is on the allowlist, the server's half is not (a view may hide what the
    // planner folds). It asks; Enter keeps, nothing runs.
    let view = format!("public.it_asplan_v_{tag}");
    struct DropView(String, String);
    impl Drop for DropView {
        fn drop(&mut self) {
            let _ = pg_clean::run_fresh(&self.0, &format!("DROP VIEW IF EXISTS {}", self.1));
        }
    }
    let _view = DropView(url.clone(), view.clone());
    pg_clean::run_fresh(&url, &format!("CREATE VIEW {view} AS SELECT x FROM {table}")).unwrap();
    run_and_wait(&mut app, &mut rx, &format!("EXPLAIN SELECT * FROM {view}"), None).await;
    app.focus = Focus::Results;
    press(&mut app, 'P');
    pump(&mut app, &mut rx, 10, |a| a.overlays.confirm().is_some()).await;
    assert!(idle(&app, 0), "nothing runs before the answer");
    // The question opened by itself: it takes keys once it has been on screen a moment.
    let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    t.draw(|f| datarig_tui::screens::draw(f, &mut app)).unwrap();
    tokio::time::sleep(datarig_tui::app::overlay::ARM_DELAY + Duration::from_millis(50)).await;
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert!(app.overlays.confirm().is_none() && idle(&app, 0));
    assert_eq!(app.tab().exec.view, ResultView::Rows, "still the text plan");
    // A write under ANALYZE runs again, and is rolled back again.
    as_plan(&mut app, &mut rx, &format!("EXPLAIN ANALYZE DELETE FROM {table} WHERE x = 2"), true).await;
    assert_eq!(plan(&app).nodes[0].op, "Delete");
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    assert_eq!(obs.column(&format!("SELECT count(*) FROM {table}")).await, ["3"], "rolled back");
}

/// A read-only policy: the app refuses a DELETE and a call of a function that is not a
/// built-in, and sends nothing; a writing function reached through a view, which the app does
/// not inspect, reaches the server, which refuses it; nothing changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_policy_holds_in_the_app_and_on_the_server() {
    let Some(url) = pg_url("a_read_only_policy_holds_in_the_app_and_on_the_server") else { return };
    let tag = format!("ro{}", std::process::id());
    let table = format!("public.it_ro_{tag}");
    let func = format!("public.it_ro_write_{tag}");
    let view = format!("public.zz_it_ro_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    // `CASCADE`: the view that calls it goes with it.
    struct DropFunction(String, String);
    impl Drop for DropFunction {
        fn drop(&mut self) {
            let _ = pg_clean::run_fresh(&self.0, &format!("DROP FUNCTION IF EXISTS {}() CASCADE", self.1));
        }
    }
    let _func = DropFunction(url.clone(), func.clone());
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 3) AS x")).unwrap();
    let body = format!("INSERT INTO {table} VALUES (99) RETURNING x");
    pg_clean::run_fresh(&url, &format!("CREATE FUNCTION {func}() RETURNS int LANGUAGE sql VOLATILE AS $${body}$$"))
        .unwrap();
    let mut obs = Observer::open(&url).await;
    let count = format!("SELECT count(*) FROM {table}");
    let (mut app, mut rx) = safety_app(&url, &tag, Some("it-ro")).await;
    app.run(vec![format!("DELETE FROM {table} WHERE x = 1")]);
    assert!(app.tab().exec.running.is_none() && app.tab().exec.session.is_none(), "nothing was sent");
    assert!(matches!(app.status.as_ref().map(|n| &n.msg), Some(datarig_i18n::Msg::SafetyReadOnlyBlocked { .. })));
    app.run(vec![format!("SELECT {func}()")]);
    assert!(app.tab().exec.running.is_none(), "refused before it is sent");
    assert!(
        matches!(app.status.as_ref().map(|n| &n.msg),
            Some(datarig_i18n::Msg::SafetyReadOnlyBlocked { what, .. }) if what.contains(&func)),
        "names the function: {:?}",
        app.status
    );
    pg_clean::run_fresh(&url, &format!("CREATE VIEW {view} AS SELECT {func}() AS x")).unwrap();
    run_and_wait(&mut app, &mut rx, &format!("SELECT * FROM {view}"), None).await;
    let error = match &app.tab().results {
        datarig_tui::app::Results::Error(e) => e.clone(),
        other => panic!("the server refuses it: {:?}", std::mem::discriminant(other)),
    };
    assert!(error.contains("read-only transaction"), "{error}");
    run_and_wait(&mut app, &mut rx, "SHOW default_transaction_read_only", None).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("on"));
    assert_eq!(obs.column(&count).await, ["3"], "nothing changed");
}

/// Adversarial probes on a real server: `EXPLAIN ("analyze") DELETE` asks and keeps the rows,
/// and a read-only policy holds after a function turned the session's read-only default off:
/// the app refuses the plain `set_config()` and a direct call of the function, and every
/// transaction stays read-only when functions are reached through views it does not inspect.
#[tokio::test(flavor = "multi_thread")]
async fn adversarial_probes_on_a_real_server() {
    let Some(url) = pg_url("adversarial_probes_on_a_real_server") else { return };
    let tag = format!("vp{}", std::process::id());
    let table = format!("public.it_vp_{tag}");
    let write = format!("public.it_vp_write_{tag}");
    let off = format!("public.it_vp_off_{tag}");
    let (write_view, off_view) = (format!("public.zz_it_vp_write_{tag}"), format!("public.zz_it_vp_off_{tag}"));
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    // `CASCADE`: the view that calls it goes with it.
    struct DropFunction(String, String);
    impl Drop for DropFunction {
        fn drop(&mut self) {
            let _ = pg_clean::run_fresh(&self.0, &format!("DROP FUNCTION IF EXISTS {}() CASCADE", self.1));
        }
    }
    let _fns = [&write, &off].map(|f| DropFunction(url.clone(), f.clone()));
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 3) AS x")).unwrap();
    let body = format!("INSERT INTO {table} VALUES (99) RETURNING x");
    pg_clean::run_fresh(&url, &format!("CREATE FUNCTION {write}() RETURNS int LANGUAGE sql VOLATILE AS $${body}$$"))
        .unwrap();
    let body = "SELECT set_config('default_transaction_read_only', 'off', false)";
    pg_clean::run_fresh(&url, &format!("CREATE FUNCTION {off}() RETURNS text LANGUAGE sql VOLATILE AS $${body}$$"))
        .unwrap();
    for (view, f) in [(&write_view, &write), (&off_view, &off)] {
        pg_clean::run_fresh(&url, &format!("CREATE VIEW {view} AS SELECT {f}() AS x")).unwrap();
    }
    let mut obs = Observer::open(&url).await;
    let count = format!("SELECT count(*) FROM {table}");
    // (1) EXPLAIN with a quoted analyze option runs the DELETE: it asks, and the driver rolls it
    // back.
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    run_and_wait(&mut app, &mut rx, &format!("EXPLAIN (\"analyze\") DELETE FROM {table}"), Some('y')).await;
    assert!(matches!(app.tab().results, datarig_tui::app::Results::Rows(_)), "the plan");
    assert_eq!(obs.column(&count).await, ["3"]);
    drop(app);
    // The escape under a read-only policy.
    let (mut app, mut rx) = safety_app(&url, &format!("{tag}ro"), Some("it-ro")).await;
    run_and_wait(&mut app, &mut rx, "SELECT 1", None).await;
    app.run(vec!["SELECT set_config('default_transaction_read_only','off',false)".into()]);
    assert!(app.tab().exec.running.is_none(), "refused before it is sent");
    assert!(matches!(app.status.as_ref().map(|n| &n.msg), Some(datarig_i18n::Msg::SafetyReadOnlyBlocked { .. })));
    app.run(vec![format!("SELECT {off}()")]);
    assert!(app.tab().exec.running.is_none(), "a function that is not a built-in: refused");
    // What the app cannot see: a function reached through a view turns the default off.
    run_and_wait(&mut app, &mut rx, &format!("SELECT * FROM {off_view}"), None).await;
    run_and_wait(&mut app, &mut rx, "SHOW default_transaction_read_only", None).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("off"));
    let write = format!("SELECT * FROM {write_view}");
    for sql in [write.clone(), "BEGIN".into(), write, "ROLLBACK".into()] {
        run_and_wait(&mut app, &mut rx, &sql, None).await;
        if sql.starts_with("SELECT") {
            // The failure of the last run is in its Messages (the rows of the
            // run before stay in their result tab).
            let (_, e) = app.tab().exec.run.failed().unwrap_or_else(|| panic!("{sql}: refused"));
            assert!(e.contains("read-only transaction"), "{sql}: {e}");
            assert_eq!(app.tab().exec.view, datarig_tui::app::tabs::ResultView::Messages);
        }
    }
    assert_eq!(obs.column(&count).await, ["3"], "nothing changed");
}

/// Sent is not succeeded: the tab's prepared names follow what the server did.
/// ⓐ A `PREPARE` of a name that exists fails on the server: the name keeps its DELETE, so its
/// `EXECUTE` asks. ⓑ A run stopped by a failure before its `PREPARE`: the `PREPARE` never ran,
/// the `EXECUTE` still asks. Nothing is sent before the answer; the rows stay.
#[tokio::test(flavor = "multi_thread")]
async fn prepared_names_follow_what_the_server_did() {
    let Some(url) = pg_url("prepared_names_follow_what_the_server_did") else { return };
    let tag = format!("px{}", std::process::id());
    let table = format!("public.it_px_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT generate_series(1, 5) AS x")).unwrap();
    let mut obs = Observer::open(&url).await;
    let count = format!("SELECT count(*) FROM {table}");
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    // Asks, and nothing runs when the answer is no.
    async fn asks(app: &mut App, sql: &str) {
        app.run(vec![sql.to_string()]);
        assert!(app.overlays.run_confirm().is_some(), "{sql} asks first");
        assert!(app.tab().exec.running.is_none(), "nothing is sent before the answer");
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        assert!(app.tab().exec.running.is_none() && app.overlays.run_confirm().is_none());
    }
    run_and_wait(&mut app, &mut rx, &format!("PREPARE pz AS DELETE FROM {table}"), None).await;
    // ⓐ
    run_and_wait(&mut app, &mut rx, "PREPARE pz AS SELECT 1", None).await;
    assert!(matches!(&app.tab().results, datarig_tui::app::Results::Error(e) if e.contains("already exists")));
    asks(&mut app, "EXECUTE pz").await;
    assert_eq!(obs.column(&count).await, ["5"]);
    // ⓑ
    run_and_wait(&mut app, &mut rx, "DEALLOCATE ALL", None).await;
    run_and_wait(&mut app, &mut rx, &format!("PREPARE pz AS DELETE FROM {table}"), None).await;
    app.run(vec!["SELECT 1/0".into(), "PREPARE pz AS SELECT 1".into()]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert!(matches!(&app.tab().results, datarig_tui::app::Results::Error(e) if e.contains("division by zero")));
    asks(&mut app, "EXECUTE pz").await;
    assert_eq!(obs.column(&count).await, ["5"]);
    // What the server confirmed counts: a prepared read runs at once, a failed DEALLOCATE
    // leaves the name unknown (asks), a successful one forgets it.
    run_and_wait(&mut app, &mut rx, "PREPARE ok AS SELECT 7", None).await;
    run_and_wait(&mut app, &mut rx, "EXECUTE ok", None).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("7"));
    run_and_wait(&mut app, &mut rx, "DEALLOCATE pz", None).await;
    asks(&mut app, "EXECUTE pz").await;
    assert_eq!(obs.column(&count).await, ["5"], "nothing changed");
}

// ── explicit pages, counts and re-runs on a real server ───────────────────

fn press(app: &mut App, c: char) {
    let m = if c.is_ascii_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char(c), m)));
}

/// The first cell of the first row the grid shows, and the rows fetched.
fn shown_page(app: &App) -> (Option<String>, usize) {
    let t = app.tab();
    let datarig_tui::app::Results::Rows(rs) = &t.results else { return (None, 0) };
    let start = t.grid.window(rs.rows.len()).start;
    let first = match rs.cell(start, 0) {
        datarig_tui::widgets::grid::CellRef::Here(c) => c.clone(),
        _ => None,
    };
    (first, rs.rows.len())
}

/// `paging = "hold"`: a page fetched with `n`, a count asked for with `#`, a SELECT run again
/// past a portal that another statement closed, and a portal inside the user's transaction that
/// stays open.
#[tokio::test(flavor = "multi_thread")]
async fn pages_counts_and_re_runs_on_a_real_server() {
    use datarig_tui::app::{Focus, Paging};
    let Some(url) = pg_url("pages_counts_and_re_runs_on_a_real_server") else { return };
    let (mut app, mut rx) = safety_app(&url, &format!("pg{}", std::process::id()), Some("it-hold")).await;
    let sql = "SELECT g FROM generate_series(1, 1234) g ORDER BY g";
    run_and_wait(&mut app, &mut rx, sql, None).await;
    assert_eq!(shown_page(&app), (Some("1".into()), 500));
    app.focus = Focus::Results;
    press(&mut app, 'n');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert_eq!(shown_page(&app), (Some("501".into()), 1000));
    press(&mut app, '#');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert!(matches!(&app.tab().results, datarig_tui::app::Results::Rows(rs) if rs.counted == Some(1234)));
    assert!(matches!(app.tab().exec.paging, Paging::Open { in_block: false, .. }), "the count kept the portal");
    // Another statement ends the portal; its rows stay, and past them the SELECT runs again.
    run_and_wait(&mut app, &mut rx, "SET work_mem = '8MB'", None).await;
    assert_eq!(app.tab().exec.paging, Paging::Replaced);
    app.focus = Focus::Results;
    press(&mut app, 'L');
    assert_eq!(shown_page(&app), (Some("501".into()), 1000));
    press(&mut app, 'n');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert_eq!(shown_page(&app), (Some("1001".into()), 1234));
    assert!(matches!(&app.tab().results, datarig_tui::app::Results::Rows(rs) if !rs.more));
    // Inside the user's transaction the portal is never closed for being idle.
    run_and_wait(&mut app, &mut rx, "BEGIN", None).await;
    run_and_wait(&mut app, &mut rx, sql, None).await;
    assert!(matches!(app.tab().exec.paging, Paging::Open { in_block: true, .. }));
    assert_eq!(app.paging_left(), None);
    run_and_wait(&mut app, &mut rx, "ROLLBACK", None).await;
    // The block's end follows the ROLLBACK's answer.
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    assert!(!app.tab().exec.in_block);
}

/// Results read inside the user's transaction on a real server: labelled while it is open, and
/// "rolled back" once a ROLLBACK ended it (the rows stay: the ROLLBACK returned none).
#[tokio::test(flavor = "multi_thread")]
async fn results_say_they_were_read_in_a_transaction_on_a_real_server() {
    use datarig_tui::widgets::grid::TxMark;
    let Some(url) = pg_url("results_say_they_were_read_in_a_transaction_on_a_real_server") else { return };
    let (mut app, mut rx) = safety_app(&url, &format!("tx{}", std::process::id()), None).await;
    let mark = |a: &App| match &a.tab().results {
        datarig_tui::app::Results::Rows(rs) => rs.tx,
        _ => None,
    };
    run_and_wait(&mut app, &mut rx, "SELECT 1", None).await;
    assert_eq!(mark(&app), None);
    run_and_wait(&mut app, &mut rx, "BEGIN", None).await;
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.in_block).await;
    run_and_wait(&mut app, &mut rx, "SELECT 2", None).await;
    assert_eq!(mark(&app), Some(TxMark::InTx(1)));
    run_and_wait(&mut app, &mut rx, "ROLLBACK", None).await;
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
    assert_eq!(mark(&app), Some(TxMark::RolledBack));
    assert_eq!(cell(&app, 0).as_deref(), Some("2"), "the rows stay");
}

/// Past a closed portal inside the user's transaction, a SELECT run again for the user that
/// fails (division by zero on the rows it skips) runs under a savepoint: the user's
/// transaction is not aborted and keeps its insert.
#[tokio::test(flavor = "multi_thread")]
async fn a_select_run_again_in_the_users_transaction_never_aborts_it() {
    use datarig_tui::app::{Focus, Paging};
    let Some(url) = pg_url("a_select_run_again_in_the_users_transaction_never_aborts_it") else { return };
    let (mut app, mut rx) = safety_app(&url, &format!("rs{}", std::process::id()), None).await;
    run_and_wait(&mut app, &mut rx, "CREATE TEMP TABLE zz_work (x int)", None).await;
    run_and_wait(&mut app, &mut rx, "SELECT 1 / (g - 1000) AS q FROM generate_series(1, 2000) g", None).await;
    assert_eq!(shown_page(&app).1, 500);
    run_and_wait(&mut app, &mut rx, "BEGIN", None).await;
    run_and_wait(&mut app, &mut rx, "INSERT INTO zz_work VALUES (1)", None).await;
    assert_eq!(app.tab().exec.paging, Paging::Released, "nothing was held");
    app.focus = Focus::Results;
    press(&mut app, 'L'); // from Messages back to the kept rows
    assert_eq!(shown_page(&app), (Some("0".into()), 500));
    press(&mut app, 'n');
    assert!(app.tab().exec.running.is_some(), "the SELECT runs again");
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let status = app.status.as_ref().map(|n| n.render(&app.i18n).to_string()).unwrap_or_default();
    assert!(status.contains("division by zero"), "{status}");
    assert!(!app.tab().exec.tx_aborted, "the user's transaction is not aborted");
    run_and_wait(&mut app, &mut rx, "SELECT count(*) FROM zz_work", None).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("1"), "the insert is kept");
    run_and_wait(&mut app, &mut rx, "ROLLBACK", None).await;
}

/// What only the server can tell for the allowlist is asked before a count or a re-run: a
/// view's query and a function of the user's that overloads a built-in's name (`abs('x')`) are
/// code the text does not show, so the rows are neither counted nor run again, with the reason;
/// a plain table is.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_or_an_overload_is_never_run_again_on_a_real_server() {
    use datarig_tui::app::{Focus, Paging, Results};
    let Some(url) = pg_url("a_view_or_an_overload_is_never_run_again_on_a_real_server") else { return };
    let schema = format!("zz_rv_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.t AS SELECT g AS id FROM generate_series(1, 1200) g"),
        format!("CREATE VIEW {schema}.v AS SELECT * FROM {schema}.t"),
        format!("CREATE FUNCTION {schema}.abs(text) RETURNS text LANGUAGE sql AS 'SELECT $1'"),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (mut app, mut rx) = safety_app(&url, &format!("rv{}", std::process::id()), None).await;
    let status = |a: &App| a.tab().status.as_ref().map(|n| n.render(&a.i18n).to_string()).unwrap_or_default();
    let counted = |a: &App| match &a.tab().results {
        Results::Rows(rs) => rs.counted,
        _ => None,
    };
    run_and_wait(&mut app, &mut rx, &format!("SET search_path = {schema}, public"), None).await;
    for (sql, why) in [
        ("SELECT * FROM v ORDER BY id", "it reads v, which is not a table"),
        ("SELECT abs('x') AS a FROM generate_series(1, 1200)", "is also named abs"),
    ] {
        run_and_wait(&mut app, &mut rx, sql, None).await;
        assert_eq!(app.tab().exec.paging, Paging::Released, "{sql}");
        app.focus = Focus::Results;
        press(&mut app, '#');
        pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
        assert_eq!(counted(&app), None, "{sql}: not counted");
        let s = status(&app);
        assert!(s.contains("Rows are not counted for you") && s.contains(why), "{sql}: {s}");
        // Past a closed portal: not run again, nothing added.
        run_and_wait(&mut app, &mut rx, "SET work_mem = '8MB'", None).await;
        app.focus = Focus::Results;
        press(&mut app, 'L');
        assert_eq!(shown_page(&app).1, 500, "{sql}");
        press(&mut app, 'n');
        pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
        assert_eq!(shown_page(&app).1, 500, "{sql}: nothing added");
        let s = status(&app);
        assert!(s.contains("not run again for you") && s.contains(why), "{sql}: {s}");
    }
    // A plain table is counted.
    run_and_wait(&mut app, &mut rx, "SELECT * FROM t", None).await;
    app.focus = Focus::Results;
    press(&mut app, '#');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert_eq!(counted(&app), Some(1200));
}

/// By default (`paging = "no_hold"`) on a real server: while the first page of a large result
/// is on screen the tab's session is idle (not in a transaction) and holds no lock, so a
/// deploy's `ALTER TABLE` with a short `lock_timeout` goes through; `n` runs the SELECT again for
/// the next page (announced) and continues where the rows end, leaving nothing open either; a
/// count runs on its own and says it counted the rows now. A statement that is not run again
/// shows its first page only, says why, and `n` sends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn pages_not_held_leave_nothing_open_on_a_real_server() {
    use datarig_tui::app::{Focus, Paging, Results};
    let Some(url) = pg_url("pages_not_held_leave_nothing_open_on_a_real_server") else { return };
    let tag = format!("nh{}", std::process::id());
    let table = format!("public.it_nh_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {table} AS SELECT g FROM generate_series(1, 1234) g")).unwrap();
    let (mut app, mut rx) = safety_app(&url, &tag, None).await;
    let mut obs = Observer::open(&url).await;
    let held = format!(
        "SELECT a.state || ' ' || (SELECT count(*) FROM pg_catalog.pg_locks l WHERE l.pid = a.pid) \
         FROM pg_catalog.pg_stat_activity a WHERE a.application_name = 'datarig-q-{tag}'"
    );
    let alter = |column: &str| {
        format!(
            "DO $$ BEGIN SET LOCAL lock_timeout = '500ms'; \
             EXECUTE 'ALTER TABLE {table} ADD COLUMN {column} int'; END $$"
        )
    };
    let status = |a: &App| a.tab().status.as_ref().map(|n| n.render(&a.i18n).to_string()).unwrap_or_default();
    run_and_wait(&mut app, &mut rx, &format!("SELECT g FROM {table} ORDER BY g"), None).await;
    assert_eq!(shown_page(&app), (Some("1".into()), 500));
    assert_eq!(app.tab().exec.paging, Paging::Released);
    assert!(!app.tab().exec.tx_open);
    assert_eq!(obs.column(&held).await, ["idle 0"], "idle, no lock, while the page is on screen");
    pg_clean::run_fresh(&url, &alter("y")).expect("the deploy's ALTER TABLE is not blocked");
    app.focus = Focus::Results;
    press(&mut app, 'n');
    assert!(app.tab().exec.running.is_some(), "the SELECT runs again");
    assert!(status(&app).contains("Ran the SELECT again for rows 501–1,000"), "{}", status(&app));
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert_eq!(shown_page(&app), (Some("501".into()), 1000));
    assert_eq!(app.tab().exec.paging, Paging::Released);
    assert_eq!(obs.column(&held).await, ["idle 0"]);
    pg_clean::run_fresh(&url, &alter("z")).expect("not blocked after the next page either");
    press(&mut app, '#');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert!(matches!(&app.tab().results, Results::Rows(rs) if rs.counted == Some(1234) && rs.counted_now));
    assert_eq!(obs.column(&held).await, ["idle 0"], "the count left nothing open");
    press(&mut app, 'n');
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    assert_eq!(shown_page(&app), (Some("1001".into()), 1234));
    assert!(matches!(&app.tab().results, Results::Rows(rs) if !rs.more));
    assert_eq!(app.tab().exec.paging, Paging::None);

    // Not run again for the user: the first page only, with why and what to do.
    run_and_wait(&mut app, &mut rx, &format!("SELECT g, random() AS r FROM {table}"), None).await;
    assert_eq!(app.tab().exec.paging, Paging::Released);
    let s = status(&app);
    assert!(s.contains("First 500 rows only") && s.contains("random") && s.contains("paging = \"hold\""), "{s}");
    app.focus = Focus::Results;
    press(&mut app, 'n');
    assert!(app.tab().exec.running.is_none(), "nothing is sent");
    assert!(status(&app).contains("Only the first page was read"), "{}", status(&app));
    assert_eq!(shown_page(&app).1, 500);
    assert_eq!(obs.column(&held).await, ["idle 0"]);
}

/// Runs a drop statement (`url`, `sql`) at the end of a test, also when it fails.
struct DropGuard(String, String);

impl Drop for DropGuard {
    fn drop(&mut self) {
        let sql = &self.1;
        if let Err(e) = pg_clean::run_fresh(&self.0, sql) {
            let _ = writeln!(std::io::stderr(), "warning: {sql}: {e}");
        }
    }
}

/// On a real server: `Space c d` lists the server's databases and a database's
/// schemas; a console in a schema runs an unqualified `SELECT` of that schema's table; a console
/// in another database runs there; the profile's metadata session never moves.
#[tokio::test(flavor = "multi_thread")]
async fn a_console_works_in_the_database_and_schema_picked() {
    use datarig_tui::app::quick::QuickRow;
    let Some(url) = pg_url("a_console_works_in_the_database_and_schema_picked") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let pid = std::process::id();
    let (schema, db) = (format!("zz_pick_{pid}"), format!("zz_pickdb_{pid}"));
    // Dropped in reverse order: the database (its sessions closed first), then the schema.
    let _schema_guard = DropGuard(url.clone(), format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    let _db_guard = DropGuard(url.clone(), format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"));
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.zz_t (x int)"),
        format!("INSERT INTO {schema}.zz_t VALUES (7)"),
        format!("CREATE DATABASE {db}"),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
    let (mut app, mut rx) = app_with(&url, &pw);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.tree.schemas.iter().any(|s| s.name == schema)))
        .await;
    let key = |app: &mut App, c: KeyCode| app.handle_event(Event::Key(KeyEvent::new(c, KeyModifiers::NONE)));
    let pick = |app: &mut App, row: &QuickRow| {
        let q = app.overlays.quick_mut().expect("the picker");
        q.selected = q.items.iter().position(|r| r == row).unwrap_or_else(|| panic!("{row:?} in {:?}", q.items));
    };
    for c in [' ', 'c', 'd'] {
        key(&mut app, KeyCode::Char(c));
    }
    let row = |a: &App, r: &QuickRow| a.overlays.quick().is_some_and(|q| q.items.contains(r));
    let theirs = QuickRow::Database(id, db.clone());
    pump(&mut app, &mut rx, 10, |a| row(a, &theirs)).await;
    let here = QuickRow::Schema(id, "datarig".into(), schema.clone());
    assert!(row(&app, &here), "the tab's database is open");
    pick(&mut app, &here);
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.tab().context.schema.as_deref(), Some(schema.as_str()));
    app.run(vec!["SELECT x FROM zz_t".into()]);
    pump(&mut app, &mut rx, 10, |a| cell(a, 0).is_some()).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("7"), "the unqualified name is the schema's");
    let (database, schemas) = app.tab().exec.context.clone().expect("the session said where it works");
    // `public` follows the chosen schema.
    assert_eq!((database.as_str(), schemas), ("datarig", vec![schema.clone(), "public".to_string()]));
    // Another database: its schemas from a session of its own, then a console there.
    for c in [' ', 'c', 'd'] {
        key(&mut app, KeyCode::Char(c));
    }
    pump(&mut app, &mut rx, 10, |a| row(a, &theirs)).await;
    pick(&mut app, &theirs);
    key(&mut app, KeyCode::Right);
    let public = QuickRow::Schema(id, db.clone(), "public".into());
    pump(&mut app, &mut rx, 10, |a| row(a, &public)).await;
    pick(&mut app, &theirs);
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.tab().context.database.as_deref(), Some(db.as_str()));
    app.run(vec!["SELECT current_database()::text".into()]);
    pump(&mut app, &mut rx, 10, |a| cell(a, 0).is_some_and(|c| c == db)).await;
    // The explorer's metadata session still works in the profile's own database.
    assert!(app.conns.get(id).is_some_and(|c| c.tree.schemas.iter().any(|s| s.name == schema)));
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// Ends the test's own sessions (`pg_terminate_backend` of the connections tagged `tag`) when
/// the test ends, also when an assertion panics: a statement it left running goes with them.
struct EndSessions {
    url: String,
    tag: String,
}

impl Drop for EndSessions {
    fn drop(&mut self) {
        let sql = format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name LIKE 'datarig-%-{}'",
            self.tag
        );
        if let Err(e) = pg_clean::run_fresh(&self.url, &sql) {
            let _ = writeln!(std::io::stderr(), "warning: {sql}: {e}");
        }
    }
}

/// Like [`pump`], with the app's clock ticking (its timers run) as the binary's loop does.
async fn pump_ticking(app: &mut App, rx: &mut UnboundedReceiver<AppEvent>, secs: u64, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done(app) {
        assert!(Instant::now() < deadline, "timed out after {secs}s (status {:?})", app.status);
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            app.on_app_event(ev);
        }
        app.on_tick(Instant::now());
    }
}

/// A cancel of a long `UPDATE` in the user's transaction: PostgreSQL stops it at once and
/// leaves the transaction aborted, not lost. Neither the driver nor the tab closes the session:
/// the block stays (aborted) until the user ends it, on the same connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_update_in_a_transaction_aborts_the_block_and_keeps_the_session() {
    let Some(url) = pg_url("a_cancelled_update_in_a_transaction_aborts_the_block") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("cnlroll{}", std::process::id());
    let table = format!("public.it_cnlroll_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    pg_clean::run_fresh(
        &url,
        &format!("CREATE TABLE {table} AS SELECT g AS id, 0 AS v FROM generate_series(1, 6000000) g"),
    )
    .unwrap();
    pg_clean::run_fresh(&url, &format!("CREATE INDEX ON {table} (v)")).unwrap();
    // Dropped first: nothing of the test's keeps running past it.
    let _end = EndSessions { url: url.clone(), tag: tag.clone() };
    let (mut app, mut rx) = app_with(&url, &pw);
    app.set_instance_tag(&tag);
    let mut obs = Observer::open(&url).await;
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    app.run(vec!["BEGIN".into()]);
    pump(&mut app, &mut rx, 10, |a| a.tab().exec.tx_open).await;
    app.run(vec![format!("INSERT INTO {table} VALUES (-1, -1)")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0)).await;
    let pid_before =
        obs.column(&format!("SELECT pid::text FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'")).await;
    app.run(vec![format!("UPDATE {table} SET v = v + 1")]);
    // Every row: the app asks first.
    if app.overlays.run_confirm().is_some() {
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)));
    }
    pump_ticking(&mut app, &mut rx, 10, |a| a.tab().exec.running.is_some() && a.tab().exec.session.is_some()).await;
    let until = Instant::now() + Duration::from_secs(1);
    pump_ticking(&mut app, &mut rx, 10, |_| Instant::now() >= until).await;
    assert!(app.tab().exec.running.is_some(), "the update still runs");
    assert_eq!(obs.active(&tag).await.len(), 1, "on the server too");
    app.cancel();
    pump_ticking(&mut app, &mut rx, 60, |a| idle(a, 0)).await;
    let t = app.tab();
    assert!(matches!(t.results, datarig_tui::app::Results::Cancelled), "{:?}", app.status);
    assert!(t.exec.session.is_some(), "the session stays");
    // The session asks the server how the block stands after the failure, then says.
    pump_ticking(&mut app, &mut rx, 10, |a| a.tab().exec.tx_aborted).await;
    let t = app.tab();
    assert!(t.exec.tx_open && t.exec.in_block, "the block stays, aborted");
    let state = format!("SELECT state FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'");
    assert_eq!(obs.column(&state).await, ["idle in transaction (aborted)"]);
    let pid_after =
        obs.column(&format!("SELECT pid::text FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'")).await;
    assert_eq!(pid_before, pid_after, "the same connection");
    app.run(vec!["ROLLBACK".into()]);
    if app.overlays.run_confirm().is_some() {
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)));
    }
    pump(&mut app, &mut rx, 10, |a| !a.tab().exec.tx_open).await;
}

/// Manual commit on the real server: a plain read before the first write leaves the session
/// idle (no transaction); the write opens one that other sessions cannot see into, the status
/// bar counts it, and `tx.commit` makes it visible; `tx.rollback` undoes the next one.
#[tokio::test(flavor = "multi_thread")]
async fn manual_commit_keeps_a_write_to_itself_until_it_is_committed() {
    use datarig_core::policy::{CommitRule, Policy};
    use datarig_tui::app::action::Action;
    let Some(url) = pg_url("manual_commit_keeps_a_write_to_itself_until_it_is_committed") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("manual{}", std::process::id());
    let table = format!("public.it_manual_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    let mut obs = Observer::open(&url).await;
    obs.exec(&format!("CREATE TABLE {table} (x int)")).await;
    let mut p = profile(&url);
    p.policy = Some("it-manual".into());
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let mut cfg = Config { connections: vec![p], ..Config::default() };
    cfg.policies.insert("it-manual", Policy { commit: CommitRule::Manual, ..Policy::default() });
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_instance_tag(&tag);
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
    let state = format!("SELECT state FROM pg_stat_activity WHERE application_name = 'datarig-q-{tag}'");
    let count = format!("SELECT count(*) FROM {table}");

    // A plain read: no transaction stays.
    app.run(vec![format!("SELECT * FROM {table}")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && a.tab().exec.session.is_some()).await;
    assert!(!app.tab().exec.user_tx());
    assert_eq!(obs.column(&state).await, ["idle"]);
    // The write opens the transaction, kept from other sessions.
    app.run(vec![format!("INSERT INTO {table} VALUES (1), (2)")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && a.tab().exec.user_tx()).await;
    let tx = app.tab().exec.tx.clone().expect("the open transaction");
    assert!(tx.manual);
    assert_eq!((tx.changes, tx.rows), (1, 2));
    assert!(app.tx_status().is_some_and(|s| s.starts_with("TX open · 1 change · 2 rows · ")), "{:?}", app.tx_status());
    assert_eq!(obs.column(&state).await, ["idle in transaction"]);
    assert_eq!(obs.column(&count).await, ["0"], "not visible to another session");
    // The server's idle limit is the environment's plus 30s (the app rolls back first), for
    // this transaction.
    app.run(vec!["SHOW idle_in_transaction_session_timeout".into()]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("1830s"));
    // Committed: visible.
    app.dispatch(Action::TxCommit);
    pump(&mut app, &mut rx, 10, |a| !a.tab_busy(a.tab().id) && !a.tab().exec.user_tx()).await;
    assert!(
        matches!(app.status.as_ref().map(|n| &n.msg), Some(datarig_i18n::Msg::TxCommitted { count: 1, .. })),
        "{:?}",
        app.status
    );
    assert_eq!(obs.column(&count).await, ["2"]);
    assert_eq!(obs.column(&state).await, ["idle"]);
    // The next write, rolled back: gone.
    app.run(vec![format!("DELETE FROM {table} WHERE x > 0")]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && a.tab().exec.user_tx()).await;
    app.dispatch(Action::TxRollback);
    pump(&mut app, &mut rx, 10, |a| !a.tab_busy(a.tab().id) && !a.tab().exec.user_tx()).await;
    assert_eq!(obs.column(&count).await, ["2"]);
    // The idle limit went with the transaction: the session has the server's setting again.
    app.run(vec!["SHOW idle_in_transaction_session_timeout".into()]);
    pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).as_deref() != Some("1830s")).await;
    assert_eq!(cell(&app, 0).as_deref(), Some("0"), "set for the transaction only");
}

fn pooler_url(test: &str) -> Option<String> {
    match std::env::var("DATARIG_TEST_POOLER_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            if std::env::var("DATARIG_REQUIRE_POOLER").is_ok_and(|v| v == "1") {
                panic!("DATARIG_TEST_POOLER_URL must be set when DATARIG_REQUIRE_POOLER=1");
            }
            let _ = writeln!(std::io::stderr(), "SKIPPED {test} (pooler): set DATARIG_TEST_POOLER_URL");
            None
        }
    }
}

/// `tx_idle_rollback` on the real server, direct and behind a transaction pooler: once a
/// transaction opened for manual commit sat idle that long (here the wall clock jumps, as after
/// a sleep), the app sends ROLLBACK on its session, which stays: the row lock is free for
/// another session, the row is as it was, the next run goes on (on the same backend when
/// direct), and the server's own limit (10s + 30s, for that transaction) is left on no
/// connection, pooled ones included.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_manual_transaction_is_rolled_back_and_its_session_stays() {
    use datarig_core::policy::{CommitRule, Policy};
    use datarig_i18n::Msg;
    let test = "an_idle_manual_transaction_is_rolled_back_and_its_session_stays";
    let Some(url) = pg_url(test) else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let tag = format!("idlerb{}", std::process::id());
    let table = format!("public.it_idlerb_{tag}");
    let _guard = pg_clean::TableGuard::new(&url, &[&table]);
    let mut obs = Observer::open(&url).await;
    obs.exec(&format!("CREATE TABLE {table} (x int PRIMARY KEY)")).await;
    obs.exec(&format!("INSERT INTO {table} VALUES (1)")).await;
    let show = "SHOW idle_in_transaction_session_timeout";
    let default = obs.column(show).await;
    let mut targets = vec![(url.clone(), false)];
    targets.extend(pooler_url(test).map(|u| (u, true)));
    for (target, pooled) in targets {
        let mut p = profile(&target);
        p.policy = Some("it-rollback".into());
        let store = Arc::new(MemoryStore::new());
        store.set(&p.id.account(), &pw).unwrap();
        let mut cfg = Config { connections: vec![p], ..Config::default() };
        let rules = Policy {
            commit: CommitRule::Manual,
            tx_idle_warning: None,
            tx_idle_rollback: Some(Duration::from_secs(10)),
            ..Policy::default()
        };
        cfg.policies.insert("it-rollback", rules);
        let mut app = App::new(&cfg, None, Lang::En);
        app.set_secret_store(store as Arc<dyn SecretStore>);
        app.set_instance_tag(&tag);
        let (tx, mut rx) = unbounded_channel();
        app.start(tx, Startup::Normal);
        let id = first(&app);
        enter(&mut app);
        pump(&mut app, &mut rx, 10, |a| a.conns.is_connected(id)).await;
        app.run(vec!["SELECT pg_backend_pid()".into()]);
        pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
        let pid = cell(&app, 0);
        app.run(vec![format!("UPDATE {table} SET x = 100 WHERE x = 1")]);
        pump(&mut app, &mut rx, 10, |a| idle(a, 0) && a.tab().exec.user_tx()).await;
        app.run(vec![show.into()]);
        pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
        assert_eq!(cell(&app, 0).as_deref(), Some("40s"), "pooled {pooled}: the server's backstop");
        // A closed session moves the tab to a new generation.
        let generation = app.tab().exec.generation;
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        app.set_wall_clock(Arc::new(move || later));
        app.on_tick(app.now());
        assert_eq!(app.status.as_ref().map(|n| n.msg.clone()), Some(Msg::TxIdleRollingBack { time: "10s".into() }));
        pump(&mut app, &mut rx, 10, |a| !a.tab_busy(a.tab().id) && !a.tab().exec.user_tx()).await;
        let done = Msg::TxIdleRolledBack { count: 1, time: "10s".into() };
        assert_eq!(app.status.as_ref().map(|n| n.msg.clone()), Some(done), "pooled {pooled}");
        assert!(app.tab().exec.session.is_some() && app.tab().exec.generation == generation, "the session stays");
        assert_eq!(app.tx_status(), None);
        // Rolled back, and the row lock is free.
        assert_eq!(obs.column(&format!("SELECT x FROM {table} FOR UPDATE NOWAIT")).await, ["1"], "pooled {pooled}");
        // The next runs go on the same session, outside any transaction, with the server's
        // own idle limit (on every pooled connection they land on).
        for _ in 0..6 {
            app.run(vec![show.into()]);
            pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
            assert_eq!(cell(&app, 0), default.first().cloned(), "pooled {pooled}: nothing left behind");
        }
        if !pooled {
            app.run(vec!["SELECT pg_backend_pid()".into()]);
            pump(&mut app, &mut rx, 10, |a| idle(a, 0) && cell(a, 0).is_some()).await;
            assert_eq!(cell(&app, 0), pid, "the same backend");
        }
        assert!(!app.tab().exec.user_tx());
        assert!(app.tab().exec.session.is_some() && app.tab().exec.generation == generation);
    }
}

/// The first column's values of the rows the active tab holds, as shown.
fn first_column(app: &App) -> Vec<Option<String>> {
    let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { return Vec::new() };
    (0..rs.rows.len())
        .map(|r| match rs.cell(r, 0) {
            datarig_tui::widgets::grid::CellRef::Here(c) => c.clone(),
            _ => None,
        })
        .collect()
}

/// Sorting a table tab by a column (read only, the seed's `shop.products`, capped at five
/// rows): `s` on `price` sends the order with the primary key appended (prices tie), and the
/// rows come in that order; `s` again turns it, `S` on `stock` adds a key.
#[tokio::test(flavor = "multi_thread")]
async fn sorting_a_table_tab_by_a_column_orders_its_rows_on_the_server() {
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    use datarig_tui::app::action::Action;
    use datarig_tui::app::table_query::OrderKeysState;
    let Some(url) = pg_url("sorting_a_table_tab_by_a_column_orders_its_rows_on_the_server") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("datarig-it-sort-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(&url);
    let tab = TabState {
        id: workspace::new_id(),
        kind: workspace::TabKind::Table,
        script: None,
        profile: Some(p.id),
        cursor: (0, 0),
        top: 0,
        console: 0,
        table: Some(("shop".into(), "products".into())),
        ddl: None,
        results: None,
        database: None,
        schema: None,
        filter: None,
        order: Vec::new(),
        limit: Some(5),
        file: None,
        walk: None,
        hidden: None,
        invisible: None,
    };
    let ws =
        WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
    workspace::save(&dir.join("state"), &ws).unwrap();
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_paths(paths);
    app.whats_new_paused = true;
    app.set_instance_tag(&format!("sort{}", std::process::id()));
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    app.dispatch(Action::RunStatement);
    let keys_known =
        |a: &App| matches!(a.tab().doc.table_query.as_ref().map(|q| &q.order_keys), Some(OrderKeysState::Known { .. }));
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 > 0).await;
    // The first run went before the profile's metadata session was open: the next one reads
    // the table's keys with it.
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 > 0 && keys_known(a)).await;
    let col = |app: &App, name: &str| match &app.tab().results {
        datarig_tui::app::Results::Rows(rs) => rs.columns.iter().position(|c| c.meta.name == name).unwrap(),
        _ => panic!("no rows"),
    };
    let sent = |app: &App| app.tab().exec.run.statements.iter().map(|s| s.sql.clone()).collect::<Vec<_>>();
    let ids = |v: &[&str]| v.iter().map(|s| Some(s.to_string())).collect::<Vec<_>>();
    app.focus = Focus::Results;
    app.tab_mut().grid.col = col(&app, "price");
    let qid = app.tab().exec.query_id;
    press(&mut app, 's');
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && a.tab().exec.query_id != qid && held_rows(a).0 > 0).await;
    assert_eq!(sent(&app), [r#"SELECT * FROM "shop"."products" ORDER BY "price" ASC, "id" ASC"#]);
    let up = first_column(&app);
    assert_eq!(up.len(), 5);
    let qid = app.tab().exec.query_id;
    press(&mut app, 's');
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && a.tab().exec.query_id != qid && held_rows(a).0 > 0).await;
    assert_eq!(sent(&app), [r#"SELECT * FROM "shop"."products" ORDER BY "price" DESC, "id" ASC"#]);
    // The seed's dearest products; two of them cost the same, in the order of their keys.
    assert_eq!(first_column(&app), ids(&["298", "393", "452", "454", "76"]));
    assert_ne!(up, first_column(&app));
    // The cursor stayed on its column: `S` on `stock` adds it after `price`.
    assert_eq!(app.tab().grid.col, col(&app, "price"));
    app.tab_mut().grid.col = col(&app, "stock");
    let qid = app.tab().exec.query_id;
    press(&mut app, 'S');
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && a.tab().exec.query_id != qid && held_rows(a).0 > 0).await;
    assert_eq!(sent(&app), [r#"SELECT * FROM "shop"."products" ORDER BY "price" DESC, "stock" ASC, "id" ASC"#]);
    assert_eq!(first_column(&app), ids(&["298", "393", "452", "454", "76"]));
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The active table tab's keys are read on its metadata session.
fn keys_known(app: &App) -> bool {
    use datarig_tui::app::table_query::OrderKeysState;
    matches!(app.tab().doc.table_query.as_ref().map(|q| &q.order_keys), Some(OrderKeysState::Known { .. }))
}

/// The values of column `col` of the rows the active tab holds, in order.
fn held_column(app: &App, col: usize) -> Vec<Option<String>> {
    let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { return Vec::new() };
    let mut out = Vec::new();
    rs.rows.for_each_chunk(0..rs.rows.len(), 64, |rows| out.extend(rows.iter().map(|r| r[col].clone()))).unwrap();
    out
}

/// Filter by value on the active table tab: the cursor on the cells of column `name` of the
/// rows whose `id` is in `ids` (one cell, or a range down the column), grid key `key` (`=` only
/// the value, `!` everything but it) pressed, the run waited for; then the ids of the rows it
/// read, and the filter text it ran.
async fn by_value(
    app: &mut App,
    rx: &mut UnboundedReceiver<AppEvent>,
    ids: &[&str],
    name: &str,
    key: char,
) -> (Vec<String>, String) {
    let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { panic!("no rows") };
    let col = rs.columns.iter().position(|c| c.meta.name == name).expect("the column");
    let held = held_column(app, 0);
    let at = |id: &str| held.iter().position(|v| v.as_deref() == Some(id)).expect("the row");
    let (first, last) = (at(ids[0]), at(ids[ids.len() - 1]));
    assert_eq!(last + 1 - first, ids.len(), "the rows are next to each other");
    let g = &mut app.tab_mut().grid;
    (g.row, g.col, g.anchor) = (last, col, (ids.len() > 1).then_some((first, col)));
    app.focus = Focus::Results;
    press(app, key);
    let landed = |a: &App| {
        a.tab().doc.table_query.as_ref().is_some_and(|q| {
            q.failure().is_some() || q.requested.as_ref().is_some_and(|(_, r)| q.shown.as_ref() == Some(r))
        })
    };
    pump(app, rx, 30, |a| idle(a, 0) && landed(a)).await;
    let tq = app.tab().doc.table_query.as_ref().unwrap();
    assert!(tq.failure().is_none(), "{:?}", app.tab().status.as_ref().map(|n| n.render(&app.i18n).to_string()));
    let text = tq.shown.as_ref().and_then(|q| q.filter.as_ref()).map(|f| f.text.clone()).unwrap_or_default();
    let mut got: Vec<String> = held_column(app, 0).into_iter().flatten().collect();
    got.sort();
    (got, text)
}

/// Filter by a cell's value (`=`, `!`) on PostgreSQL, for text (and text of the `C`
/// collation), a number, a time with its zone, bytes and NULL, one cell and several: each
/// condition reads back the rows it names. Makes `public.zz_it_byvalue_<pid>` and drops it.
#[tokio::test(flavor = "multi_thread")]
async fn filter_by_value_reads_back_the_rows_it_names() {
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    use datarig_tui::app::action::Action;
    use datarig_tui::app::table_filter::TableAction;
    let Some(url) = pg_url("filter_by_value_reads_back_the_rows_it_names") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let table = format!("zz_it_byvalue_{}", std::process::id());
    let t = format!("public.{table}");
    let _guard = pg_clean::TableGuard::new(&url, &[&t]);
    let create = format!(
        "CREATE TABLE {t} (id int PRIMARY KEY, name text, c text COLLATE \"C\", n numeric, at timestamptz, b bytea)"
    );
    pg_clean::run_fresh(&url, &create).unwrap();
    pg_clean::run_fresh(
        &url,
        &format!(
            "INSERT INTO {t} VALUES (1, 'Apple', 'Apple', 1.50, '2026-11-10 09:30:00+00', '\\x01ab'), \
             (2, 'apple pie', 'apple pie', 2, '2026-11-10 10:00:00+00', '\\x00'), \
             (3, NULL, NULL, NULL, NULL, NULL), \
             (4, '50%_off', '50%_off', 3.25, '2026-11-11 00:00:00+00', '\\x0102'), \
             (5, '50ab_off2', '50ab_off2', 4, '2026-11-12 00:00:00+00', '\\x03')"
        ),
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("datarig-it-byvalue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(&url);
    let tab = TabState {
        id: workspace::new_id(),
        kind: workspace::TabKind::Table,
        script: None,
        profile: Some(p.id),
        cursor: (0, 0),
        top: 0,
        console: 0,
        table: Some(("public".into(), table.clone())),
        ddl: None,
        results: None,
        database: None,
        schema: None,
        filter: None,
        order: Vec::new(),
        limit: None,
        file: None,
        walk: None,
        hidden: None,
        invisible: None,
    };
    let ws =
        WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
    workspace::save(&dir.join("state"), &ws).unwrap();
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_paths(paths);
    app.whats_new_paused = true;
    app.set_instance_tag(&format!("byvalue{}", std::process::id()));
    let (tx, mut rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    assert!(app.tab().is_table());
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 5).await;
    // The first run went before the profile's metadata session was open: the next one reads
    // the table's keys with it, and whether each column's collation is deterministic.
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 5 && keys_known(a)).await;
    // As the session shows it (its time zone decides the offset).
    let at = |id: &str| held_column(&app, 4)[id.parse::<usize>().unwrap() - 1].clone().unwrap();
    let (at1, at2) = (at("1"), at("2"));
    // The cells (by `id`), the column, the key, the ids it reads back and the filter it runs.
    type Case<'a> = (&'a [&'a str], &'a str, char, &'a [&'a str], String);
    let cases: Vec<Case> = vec![
        (&["1"], "name", '=', &["1"], "name = 'Apple'".into()),
        (&["1"], "name", '!', &["2", "3", "4", "5"], "name IS DISTINCT FROM 'Apple'".into()),
        (&["1"], "c", '=', &["1"], "c = 'Apple'".into()),
        // `%` and `_` of the value are no pattern.
        (&["4"], "name", '=', &["4"], "name = '50%_off'".into()),
        (&["1"], "n", '=', &["1"], "n = 1.50".into()),
        (&["1"], "n", '!', &["2", "3", "4", "5"], "n IS DISTINCT FROM 1.50".into()),
        (&["2"], "at", '!', &["1", "3", "4", "5"], format!("at IS DISTINCT FROM '{at2}'")),
        (&["1"], "at", '=', &["1"], format!("at = '{at1}'")),
        (&["1"], "b", '=', &["1"], r"b = E'\\x01ab'::pg_catalog.bytea".into()),
        (&["4"], "b", '!', &["1", "2", "3", "5"], r"b IS DISTINCT FROM E'\\x0102'::pg_catalog.bytea".into()),
        (&["3"], "name", '=', &["3"], "name IS NULL".into()),
        (&["3"], "name", '!', &["1", "2", "4", "5"], "name IS NOT NULL".into()),
        (&["1", "2", "3"], "name", '=', &["1", "2", "3"], "(name IN ('Apple', 'apple pie') OR name IS NULL)".into()),
        (
            &["1", "2", "3"],
            "name",
            '!',
            &["4", "5"],
            "(name NOT IN ('Apple', 'apple pie') AND name IS NOT NULL)".into(),
        ),
        (&["1", "2"], "n", '!', &["3", "4", "5"], "(n NOT IN (1.50, 2) OR n IS NULL)".into()),
    ];
    for (cells, name, key, want, text) in cases {
        let (got, ran) = by_value(&mut app, &mut rx, cells, name, key).await;
        assert_eq!(ran, text, "{name} {key}");
        assert_eq!(got, want.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "{text}");
        app.dispatch(Action::Table(TableAction::Clear));
        pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 5).await;
    }
    // `!` is added to the conditions there are; `=` takes the place of the column's own.
    by_value(&mut app, &mut rx, &["1"], "name", '!').await;
    let (got, ran) = by_value(&mut app, &mut rx, &["4"], "n", '!').await;
    assert_eq!(ran, "name IS DISTINCT FROM 'Apple' AND n IS DISTINCT FROM 3.25");
    assert_eq!(got, ["2", "3", "5"]);
    let (got, ran) = by_value(&mut app, &mut rx, &["2"], "n", '=').await;
    assert_eq!(ran, "name IS DISTINCT FROM 'Apple' AND n = 2");
    assert_eq!(got, ["2"]);
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An app with one table tab on `schema.table` of the profile of `url`, put back from a
/// workspace in `dir` (nothing run yet).
fn table_tab_app(url: &str, schema: &str, table: &str, dir: &std::path::Path) -> (App, UnboundedReceiver<AppEvent>) {
    use datarig_core::workspace::{self, ExplorerState, TabState, WorkspaceState};
    let pw = datarig_core::profile::dsn::parse(url).unwrap().password.unwrap_or_default();
    let _ = std::fs::remove_dir_all(dir);
    let paths = datarig_core::paths::Paths { data: Some(dir.join("data")), state: Some(dir.join("state")) };
    let p = profile(url);
    let tab = TabState {
        id: workspace::new_id(),
        kind: workspace::TabKind::Table,
        script: None,
        profile: Some(p.id),
        cursor: (0, 0),
        top: 0,
        console: 0,
        table: Some((schema.into(), table.into())),
        ddl: None,
        results: None,
        database: None,
        schema: None,
        filter: None,
        order: Vec::new(),
        limit: None,
        file: None,
        walk: None,
        hidden: None,
        invisible: None,
    };
    let ws =
        WorkspaceState { active: 0, explorer: ExplorerState::default(), tabs: vec![tab], unknown_tabs: Vec::new() };
    workspace::save(&dir.join("state"), &ws).unwrap();
    let store = Arc::new(MemoryStore::new());
    store.set(&p.id.account(), &pw).unwrap();
    let cfg = Config { connections: vec![p], ..Config::default() };
    let mut app = App::new(&cfg, None, Lang::En);
    app.set_secret_store(store as Arc<dyn SecretStore>);
    app.set_paths(paths);
    app.whats_new_paused = true;
    app.set_instance_tag(&format!("tt{}", std::process::id()));
    let (tx, rx) = unbounded_channel();
    app.start(tx, Startup::Normal);
    assert!(app.tab().is_table());
    (app, rx)
}

/// The filter of the active table tab applied again as it is (`f`, `Enter`), the run
/// waited for: the ids of the rows read, the filter text and the statement it ran.
async fn apply_line_again(app: &mut App, rx: &mut UnboundedReceiver<AppEvent>) -> (Vec<String>, String, Vec<String>) {
    let qid = app.tab().exec.query_id;
    app.focus = Focus::Results;
    press(app, 'f');
    app.handle_event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    let landed = |a: &App| {
        a.tab().exec.query_id != qid
            && a.tab().doc.table_query.as_ref().is_some_and(|q| {
                q.failure().is_some() || q.requested.as_ref().is_some_and(|(_, r)| q.shown.as_ref() == Some(r))
            })
    };
    pump(app, rx, 30, |a| idle(a, 0) && landed(a)).await;
    let tq = app.tab().doc.table_query.as_ref().unwrap();
    assert!(tq.failure().is_none(), "{:?}", app.tab().status.as_ref().map(|n| n.render(&app.i18n).to_string()));
    let text = tq.shown.as_ref().and_then(|q| q.filter.as_ref()).map(|f| f.text.clone()).unwrap_or_default();
    let mut got: Vec<String> = held_column(app, 0).into_iter().flatten().collect();
    got.sort();
    let sent = app.tab().exec.run.statements.iter().map(|s| s.sql.clone()).collect();
    (got, text, sent)
}

/// Filter by a value with a line break (LF, CR, CRLF) on PostgreSQL: the condition reads back
/// the row it names, and the filter applied again from the dialog runs the same statement and
/// reads the same rows (the dialog holds the text that ran). Makes `public.zz_it_breaks_<pid>` and drops
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn filter_by_a_value_with_line_breaks_reads_the_same_rows_from_the_line() {
    use datarig_tui::app::action::Action;
    use datarig_tui::app::table_filter::TableAction;
    let Some(url) = pg_url("filter_by_a_value_with_line_breaks_reads_the_same_rows_from_the_line") else { return };
    let table = format!("zz_it_breaks_{}", std::process::id());
    let t = format!("public.{table}");
    let _guard = pg_clean::TableGuard::new(&url, &[&t]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {t} (id int PRIMARY KEY, name text)")).unwrap();
    let rows = "(1, E'a\\nb'), (2, E'a\\rb'), (3, E'a\\r\\nb'), (4, 'a b'), (5, E'a\\n')";
    pg_clean::run_fresh(&url, &format!("INSERT INTO {t} VALUES {rows}")).unwrap();
    let dir = std::env::temp_dir().join(format!("datarig-it-breaks-{}", std::process::id()));
    let (mut app, mut rx) = table_tab_app(&url, "public", &table, &dir);
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 5).await;
    type Case<'a> = (&'a [&'a str], char, &'a [&'a str], &'a str);
    let cases: &[Case] = &[
        (&["1"], '=', &["1"], r"name = E'a\nb'"),
        (&["2"], '=', &["2"], r"name = E'a\rb'"),
        (&["3"], '=', &["3"], r"name = E'a\r\nb'"),
        (&["1"], '!', &["2", "3", "4", "5"], r"name IS DISTINCT FROM E'a\nb'"),
        (&["1", "2", "3"], '=', &["1", "2", "3"], r"name IN (E'a\nb', E'a\rb', E'a\r\nb')"),
    ];
    for (cells, key, want, text) in cases {
        let (got, ran) = by_value(&mut app, &mut rx, cells, "name", *key).await;
        assert_eq!(ran, *text, "{key}");
        assert_eq!(got, want.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "{text}");
        let first = app.tab().exec.run.statements.iter().map(|s| s.sql.clone()).collect::<Vec<_>>();
        let (again, ran_again, sent) = apply_line_again(&mut app, &mut rx).await;
        assert_eq!((again, ran_again), (got, ran), "the line applied again: {text}");
        assert_eq!(sent, first, "the same statement: {text}");
        app.dispatch(Action::Table(TableAction::Clear));
        pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 5).await;
    }
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A column whose name holds a line break, next to one whose name has a space there: a filter
/// shown on one line cannot hold the first name as it is, so `=` and `!` on it are refused, and
/// `s` / `S` too; nothing is sent. The second filters and sorts as usual, and
/// reads back its rows. Makes schema `zz_it_lf_<pid>` and drops it.
#[tokio::test(flavor = "multi_thread")]
async fn a_column_named_with_a_line_break_is_neither_filtered_nor_sorted() {
    use datarig_tui::app::action::Action;
    let Some(url) = pg_url("a_column_named_with_a_line_break_is_neither_filtered_nor_sorted") else { return };
    let schema = format!("zz_it_lf_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    let s = &schema;
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!("CREATE TABLE {s}.zz_names (id int PRIMARY KEY, \"a\nb\" text, \"a b\" text)"),
        format!("INSERT INTO {s}.zz_names VALUES (1, 'x', 'y'), (2, 'y', 'x')"),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
    let dir = std::env::temp_dir().join(format!("datarig-it-lf-{}", std::process::id()));
    let (mut app, mut rx) = table_tab_app(&url, &schema, "zz_names", &dir);
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 2).await;
    let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { panic!("no rows") };
    let lf = rs.columns.iter().position(|c| c.meta.name == "a\nb").expect("the column");
    let held = held_column(&app, 0);
    let row = held.iter().position(|v| v.as_deref() == Some("1")).unwrap();
    let g = &mut app.tab_mut().grid;
    (g.row, g.col, g.anchor) = (row, lf, None);
    app.focus = Focus::Results;
    let qid = app.tab().exec.query_id;
    for key in ['=', '!'] {
        press(&mut app, key);
        assert_eq!(app.tab().exec.query_id, qid, "{key}: nothing sent");
        let said = app.transient.as_ref().map(|(n, _)| n.render(&app.i18n).to_string()).unwrap_or_default();
        assert!(said.contains("a line break in the column name"), "{key}: {said}");
    }
    for key in ['s', 'S'] {
        press(&mut app, key);
        assert_eq!(app.tab().exec.query_id, qid, "{key}: nothing sent");
        let tq = app.tab().doc.table_query.as_ref().unwrap();
        assert!(tq.draft.order.is_empty(), "{key}");
    }
    // The column named with a space: filtered and sorted, its own rows read back.
    let (got, ran) = by_value(&mut app, &mut rx, &["1"], "a b", '=').await;
    assert_eq!(ran, "\"a b\" = 'y'");
    assert_eq!(got, ["1"]);
    let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { panic!("no rows") };
    let sp = rs.columns.iter().position(|c| c.meta.name == "a b").expect("the column");
    app.tab_mut().grid.col = sp;
    press(&mut app, 's');
    pump(&mut app, &mut rx, 30, |a| {
        idle(a, 0)
            && a.tab()
                .doc
                .table_query
                .as_ref()
                .is_some_and(|q| q.shows_applied() && q.shown.as_ref().is_some_and(|s| !s.order.is_empty()))
    })
    .await;
    let tq = app.tab().doc.table_query.as_ref().unwrap();
    assert!(tq.failure().is_none());
    let keys: Vec<_> = tq.shown.as_ref().unwrap().order.iter().map(|k| k.col.as_str()).collect();
    assert_eq!(keys.first().copied(), Some("a b"));
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PostgreSQL's "contains" (`ILIKE`) is offered only on a column whose collation the key-only
/// catalog read says is deterministic: in the filter dialog's operators of a column of a
/// nondeterministic ICU collation it is dimmed with why, and "starts with" (`LIKE`) is dimmed
/// before PostgreSQL 18, which refuses it, and offered from 18 on; nothing is sent. On the
/// column of the default collation "contains" is offered, runs and reads back its rows. Makes
/// schema `zz_it_coll_<pid>` with the collation `zz_ci` and a table in it, and drops them.
#[tokio::test(flavor = "multi_thread")]
async fn the_dialog_offers_patterns_only_where_the_collation_takes_them() {
    use datarig_tui::app::action::Action;
    let Some(url) = pg_url("the_dialog_offers_patterns_only_where_the_collation_takes_them") else { return };
    let schema = format!("zz_it_coll_{}", std::process::id());
    let _guard = SchemaGuard { url: url.clone(), schema: schema.clone() };
    let s = &schema;
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!("CREATE COLLATION {s}.zz_ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)"),
        format!("CREATE TABLE {s}.zz_words (id int PRIMARY KEY, ci text COLLATE {s}.zz_ci, plain text)"),
        format!(
            "INSERT INTO {s}.zz_words VALUES (1, 'Apple', 'Apple'), (2, 'apple pie', 'apple pie'), (3, 'pear', 'pear')"
        ),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
    let dir = std::env::temp_dir().join(format!("datarig-it-coll-{}", std::process::id()));
    let (mut app, mut rx) = table_tab_app(&url, &schema, "zz_words", &dir);
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 3).await;
    // The keys (and the collations) are read with the next run, on the metadata session.
    app.dispatch(Action::RunStatement);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && held_rows(a).0 == 3 && keys_known(a)).await;
    let key = |app: &mut App, code: KeyCode| app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    // The dialog on column `name`, a condition added: the operators it offers.
    let offers = |app: &mut App, name: &str| {
        let datarig_tui::app::Results::Rows(rs) = &app.tab().results else { panic!("no rows") };
        let col = rs.columns.iter().position(|c| c.meta.name == name).unwrap();
        let g = &mut app.tab_mut().grid;
        (g.row, g.col, g.anchor) = (0, col, None);
        app.focus = Focus::Results;
        press(app, 'f');
        key(app, KeyCode::Right);
        key(app, KeyCode::Char(' '));
        app.filter_dialog_offers().expect("the operators of the condition")
    };
    let why = |offers: &[(String, Option<String>)], op: &str| {
        offers.iter().find(|(o, _)| o == op).unwrap_or_else(|| panic!("{op}: {offers:?}")).1.clone()
    };
    let qid = app.tab().exec.query_id;
    let ci = offers(&mut app, "ci");
    assert_eq!(why(&ci, "contains").as_deref(), Some("PostgreSQL refuses ILIKE on the column's collation"));
    assert_eq!(why(&ci, "="), None, "equality is offered");
    // "starts with" (`LIKE`) there: PostgreSQL before 18 refuses it, 18 takes it.
    let before_18 = "DO $$ BEGIN IF current_setting('server_version_num')::int < 180000 \
                     THEN RAISE EXCEPTION 'before 18'; END IF; END $$";
    let pg18 = match pg_clean::run_fresh(&url, before_18) {
        Ok(()) => true,
        Err(e) if e.contains("before 18") => false,
        Err(e) => panic!("{e}"),
    };
    match pg18 {
        true => assert_eq!(why(&ci, "starts with"), None, "offered from 18 on"),
        false => {
            assert_eq!(why(&ci, "starts with").as_deref(), Some("The server refuses LIKE on the column's collation"))
        }
    }
    // Picked anyway: not taken, nothing sent.
    let at = ci.iter().position(|(o, _)| o == "contains").unwrap();
    key(&mut app, KeyCode::Left);
    key(&mut app, KeyCode::Char(' '));
    for _ in 0..at {
        key(&mut app, KeyCode::Down);
    }
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.filter_dialog_draft().map(|d| d.0).as_deref(), Some(""), "no condition taken");
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Esc);
    assert!(!app.overlays.is_open(datarig_tui::app::overlay::OverlayKind::FilterDialog));
    assert_eq!(app.tab().exec.query_id, qid, "nothing sent");
    // The column of the default collation: offered, and it reads back its rows.
    let plain = offers(&mut app, "plain");
    assert_eq!(why(&plain, "contains"), None);
    let at = plain.iter().position(|(o, _)| o == "contains").unwrap();
    key(&mut app, KeyCode::Left);
    key(&mut app, KeyCode::Char(' '));
    for _ in 0..at {
        key(&mut app, KeyCode::Down);
    }
    key(&mut app, KeyCode::Enter);
    for c in "Apple".chars() {
        press(&mut app, c);
    }
    key(&mut app, KeyCode::Enter);
    pump(&mut app, &mut rx, 30, |a| idle(a, 0) && a.tab().exec.query_id != qid && held_rows(a).0 == 2).await;
    let filter =
        app.tab().doc.table_query.as_ref().and_then(|q| q.shown.as_ref()?.filter.as_ref().map(|f| f.text.clone()));
    assert_eq!(filter.as_deref(), Some("plain ILIKE '%Apple%' ESCAPE '!'"));
    let mut ids: Vec<_> = held_column(&app, 0).into_iter().flatten().collect();
    ids.sort();
    assert_eq!(ids, ["1", "2"]);
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A range of dates copied with `y` in a session that writes dates as `SQL, DMY`, pasted with
/// `g p` into the same table read again after `RESET DateStyle` (ISO): the copied text
/// `[02/01/2026,05/01/2026)` names other dates there (1 February, not 2 January), so the paste
/// is refused, saying in which settings each side writes dates, and nothing reaches the table.
/// Makes `public.zz_it_datestyle_<pid>` and drops it; sets only its own session's settings.
#[tokio::test(flavor = "multi_thread")]
async fn a_range_copied_in_another_date_style_is_not_pasted_as_other_dates() {
    use datarig_tui::app::Results;
    use datarig_tui::app::action::Action;
    use datarig_tui::app::edit::EditAction;
    let Some(url) = pg_url("a_range_copied_in_another_date_style_is_not_pasted_as_other_dates") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let t = format!("public.zz_it_datestyle_{}", std::process::id());
    let _guard = pg_clean::TableGuard::new(&url, &[&t]);
    pg_clean::run_fresh(&url, &format!("CREATE TABLE {t} (id int PRIMARY KEY, r daterange)")).unwrap();
    pg_clean::run_fresh(&url, &format!("INSERT INTO {t} VALUES (1, '[2026-01-02,2026-01-05)'), (2, NULL)")).unwrap();
    let (mut app, mut rx) = app_with(&url, &pw);
    let clip = KeptClipboard::default();
    let c = clip.clone();
    app.set_clipboard(Arc::new(move || Ok(Box::new(c.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)));
    app.set_env_lookup(Arc::new(|_| None));
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 10, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    let select = format!("SELECT id, r FROM {t} ORDER BY id");
    let cell_at = |app: &App, r: usize, c: usize| match &app.tab().results {
        Results::Rows(rs) => match rs.cell(r, c) {
            datarig_tui::widgets::grid::CellRef::Here(v) => v.clone(),
            _ => None,
        },
        _ => None,
    };
    run_and_wait(&mut app, &mut rx, "SET DateStyle = 'SQL, DMY'", None).await;
    run_and_wait(&mut app, &mut rx, &select, None).await;
    assert_eq!(cell_at(&app, 0, 1).as_deref(), Some("[02/01/2026,05/01/2026)"));
    // The server says the statement runs no code that could change the settings within it.
    pump(&mut app, &mut rx, 10, |a| matches!(&a.tab().results, Results::Rows(rs) if rs.text_in.is_some())).await;
    app.focus = datarig_tui::app::Focus::Results;
    (app.tab_mut().grid.row, app.tab_mut().grid.col) = (0, 1);
    press(&mut app, 'y');
    run_and_wait(&mut app, &mut rx, "RESET DateStyle", None).await;
    run_and_wait(&mut app, &mut rx, &select, None).await;
    assert_eq!(cell_at(&app, 0, 1).as_deref(), Some("[2026-01-02,2026-01-05)"), "read in ISO now");
    app.focus = datarig_tui::app::Focus::Results;
    app.transient = None;
    (app.tab_mut().grid.row, app.tab_mut().grid.col) = (1, 1);
    press(&mut app, 'g');
    press(&mut app, 'p');
    // The table's structure is read first; then the paste is done or refused.
    let landed = |a: &App| {
        a.transient.as_ref().is_some_and(|(n, _)| {
            let said = n.render(&a.i18n).to_string();
            said.starts_with("Pasted") || said.starts_with("Not pasted")
        })
    };
    pump(&mut app, &mut rx, 10, landed).await;
    let said = app.transient.as_ref().map(|(n, _)| n.render(&app.i18n).to_string()).unwrap_or_default();
    let pending = match &app.tab().results {
        Results::Rows(rs) => rs.edit.batch.value(1, 1).cloned(),
        _ => None,
    };
    if pending.is_some() {
        // Pasted: applied as the user would, so the table shows what the paste stores.
        app.dispatch(Action::Edit(EditAction::Apply));
        press(&mut app, 'y');
        pump(&mut app, &mut rx, 10, |a| matches!(&a.tab().results, Results::Rows(rs) if rs.edit.batch.is_empty()))
            .await;
    }
    // What row 2 holds, read in ISO: never other dates than row 1's.
    let check = format!(
        "DO $$ DECLARE v text; BEGIN SELECT r::text INTO v FROM {t} WHERE id = 2; \
         IF v IS DISTINCT FROM NULL THEN RAISE EXCEPTION 'row 2 holds %', v; END IF; END $$"
    );
    pg_clean::run_fresh(&url, &check).unwrap_or_else(|e| panic!("the paste stored other dates: {e} (said: {said})"));
    assert!(
        said.starts_with(
            "Not pasted: column \u{201C}r\u{201D} was copied as text whose dates and times are written in DateStyle \
             SQL, DMY"
        ),
        "{said}"
    );
    assert!(said.contains("this session reads such text in DateStyle ISO"), "{said}");
    assert_eq!(pending, None);
    app.dispatch(Action::Quit);
}

/// Statements run on a fresh connection when it drops, also when the test fails.
struct Undo(String, Vec<String>);

impl Drop for Undo {
    fn drop(&mut self) {
        for sql in &self.1 {
            if let Err(e) = pg_clean::run_fresh(&self.0, sql) {
                let _ = writeln!(std::io::stderr(), "warning: {sql}: {e}");
            }
        }
    }
}

/// `g d` and `g r` (#324) on PostgreSQL: a key of two columns (numeric and text with a quote),
/// keys to unique keys of uuid, timestamptz and bytea, each opening the table filtered to the
/// row it joins; a NULL key refused; a row a `NOT VALID` key points to nothing from opens with no
/// row and says so; an open tab with exactly that filter used again. A role that may not read
/// the referenced table sees it among the keys (PostgreSQL lists every table): its tab opens
/// filtered and the server refuses the read. `K` (#895) peeks at the same rows below the cell,
/// says why not on a NULL key and that nothing matches the key not checked. Makes schema
/// `zz_follow_<pid>` and role `zz_follow_<pid>`, and drops them.
#[tokio::test(flavor = "multi_thread")]
async fn following_a_key_opens_the_rows_it_joins() {
    use follow_live::{follow, grid_rows, on_key, peek, rows_of, tab_with};
    let Some(url) = pg_url("following_a_key_opens_the_rows_it_joins") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let s = format!("zz_follow_{}", std::process::id());
    let _undo =
        Undo(url.clone(), vec![format!("DROP SCHEMA IF EXISTS {s} CASCADE"), format!("DROP ROLE IF EXISTS {s}")]);
    let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!(
            "CREATE TABLE {s}.p (a numeric(10,2), b text, u uuid UNIQUE, at timestamptz UNIQUE, bin bytea UNIQUE, note text, \
             PRIMARY KEY (a, b))"
        ),
        format!(
            "CREATE TABLE {s}.c (id int PRIMARY KEY, a numeric(10,2), b text, u uuid REFERENCES {s}.p (u), \
             at timestamptz REFERENCES {s}.p (at), bin bytea REFERENCES {s}.p (bin))"
        ),
        format!("INSERT INTO {s}.p VALUES (1.50, 'it''s', '{uuid}', '2026-11-10 09:30:00+00', '\\x01ab', 'plain')"),
        format!(
            "INSERT INTO {s}.c VALUES (1, 1.50, 'it''s', '{uuid}', '2026-11-10 09:30:00+00', '\\x01ab'), \
             (2, NULL, NULL, NULL, NULL, NULL), (3, 9.99, 'gone', NULL, NULL, NULL)"
        ),
        // Rows from before a NOT VALID key are not checked: row 3 points to nothing.
        format!("ALTER TABLE {s}.c ADD CONSTRAINT c_p_fk FOREIGN KEY (a, b) REFERENCES {s}.p (a, b) NOT VALID"),
        format!("CREATE ROLE {s} LOGIN PASSWORD 'zz-follow-1'"),
        format!("GRANT USAGE ON SCHEMA {s} TO {s}"),
        format!("GRANT SELECT ON {s}.c TO {s}"),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (mut app, mut rx) = app_with(&url, &pw);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 15, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    assert_eq!(rows_of(&mut app, &mut rx, &format!("SELECT * FROM {s}.c ORDER BY id")).await, 3);
    let console = app.tabs.active_index();
    let p = format!("{s}.p");
    // The key of two columns, from either of its columns.
    let (table, filter, rows, _) = follow(&mut app, &mut rx, console, 0, "b", 'd', None).await.opened();
    let two = "a = 1.50 AND b = 'it''s'";
    assert_eq!((table.as_str(), filter.as_str(), rows), (p.as_str(), two, 1));
    // Keys to unique keys of other types.
    for (col, want) in [
        ("u", format!("u = '{uuid}'")),
        // As read: in the session's time zone, with its offset (the same instant).
        ("at", "at = '2026-11-10 ".to_string()),
        ("bin", "bin = E'\\\\x01ab'::pg_catalog.bytea".to_string()),
    ] {
        let (table, filter, rows, _) = follow(&mut app, &mut rx, console, 0, col, 'd', None).await.opened();
        assert_eq!((table.as_str(), rows), (p.as_str(), 1), "{col}: {filter}");
        assert!(if col == "at" { filter.starts_with(&want) } else { filter == want }, "{col}: {filter}");
    }
    // A NULL key references nothing.
    let said = follow(&mut app, &mut rx, console, 1, "a", 'd', None).await.refused();
    assert_eq!(said, "The row references nothing: a is NULL");
    // A row a key not checked points to nothing from: the tab opens with no row, and says so.
    let (table, filter, rows, said) = follow(&mut app, &mut rx, console, 2, "a", 'd', None).await.opened();
    assert_eq!((table.as_str(), filter.as_str(), rows), (p.as_str(), "a = 9.99 AND b = 'gone'", 0));
    assert_eq!(said, "No row matches: the row the key points to was not found");
    // The same row and key again: the same tab, run again.
    let tabs = app.tabs.len();
    let again = app.tab().id;
    follow(&mut app, &mut rx, console, 2, "a", 'd', None).await.opened();
    assert_eq!((app.tabs.len(), app.tab().id), (tabs, again));
    // `g r` from the referenced row: which key (four, by name), the one of two columns.
    let parent = tab_with(&app, two);
    let (table, filter, rows, _) = follow(&mut app, &mut rx, parent, 0, "a", 'r', Some("c_p_fk")).await.opened();
    assert_eq!((table, filter, rows), (format!("{s}.c"), "a = 1.50 AND b = 'it''s'".to_string(), 1));
    // `K` (#895): below the cell, the same rows the tabs of `g d` and `g r` opened.
    let child = grid_rows(&app);
    assert!(app.tabs.activate(parent));
    let referenced = grid_rows(&app);
    // The underline (#963): a foreign key's value and each column of a key other rows reference;
    // not a plain column of the referenced row, where `K` still acts.
    assert_eq!(on_key(&mut app, console, 0, "a"), (true, true), "a foreign key's value");
    for (col, key) in [("a", true), ("b", true), ("u", true), ("at", true), ("bin", true), ("note", false)] {
        assert_eq!(on_key(&mut app, parent, 0, col), (true, key), "{col}");
    }
    assert_eq!(peek(&mut app, &mut rx, console, 0, "b", None).await.rows(), referenced);
    assert_eq!(peek(&mut app, &mut rx, parent, 0, "a", Some("c_p_fk")).await.rows(), child);
    assert_eq!(peek(&mut app, &mut rx, console, 1, "a", None).await.refused(), "The row references nothing: a is NULL");
    let said = peek(&mut app, &mut rx, console, 2, "a", None).await.text();
    assert_eq!(said, "No row matches: the row the key points to was not found");
    app.dispatch(datarig_tui::app::action::Action::Quit);

    // A role that may not read the referenced table: the tab opens filtered, the server refuses.
    let d = datarig_core::profile::dsn::parse(&url).unwrap();
    let host = format!("{}:{}", d.host, d.port.unwrap_or(5432));
    let zz = format!("postgres://{s}:zz-follow-1@{host}/{}", d.database);
    let (mut app, mut rx) = app_with(&zz, "zz-follow-1");
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 15, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    assert_eq!(rows_of(&mut app, &mut rx, &format!("SELECT * FROM {s}.c ORDER BY id")).await, 3);
    let console = app.tabs.active_index();
    let (table, filter, rows, said) = follow(&mut app, &mut rx, console, 0, "u", 'd', None).await.opened();
    assert_eq!((table.as_str(), filter.as_str(), rows), (p.as_str(), format!("u = '{uuid}'").as_str(), 0));
    assert!(said.contains("permission denied"), "{said}");
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// `g r` (#324) on PostgreSQL through a key whose column has another collation than the column
/// it references: the server checks the key by the parent's (a case-insensitive one finds the
/// child's `'a'` for the parent's `'A'`), a filter on the child compares by the child's
/// (`pid = 'A'` finds nothing), so it is refused, in words. Keys between `int4` and `int8`, and
/// `text` and `varchar` with different deterministic collations, compare alike: followed. Makes schema
/// `zz_follow_cmp_<pid>` (with its collation) and drops it.
#[tokio::test(flavor = "multi_thread")]
async fn following_a_key_back_needs_the_child_to_compare_as_the_parent() {
    use follow_live::{follow, rows_of};
    let Some(url) = pg_url("following_a_key_back_needs_the_child_to_compare_as_the_parent") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let s = format!("zz_follow_cmp_{}", std::process::id());
    let _undo = Undo(url.clone(), vec![format!("DROP SCHEMA IF EXISTS {s} CASCADE")]);
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!("CREATE COLLATION {s}.ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)"),
        format!(
            "CREATE TABLE {s}.p (id text COLLATE {s}.ci PRIMARY KEY, n int8 UNIQUE, v varchar(9) COLLATE \"POSIX\" UNIQUE)"
        ),
        format!(
            "CREATE TABLE {s}.c (id int PRIMARY KEY, pid text COLLATE \"C\" REFERENCES {s}.p (id), \
             n int4 REFERENCES {s}.p (n), v text COLLATE \"C\" REFERENCES {s}.p (v))"
        ),
        format!("INSERT INTO {s}.p VALUES ('A', 1, 'x')"),
        format!("INSERT INTO {s}.c VALUES (1, 'a', 1, 'x')"),
    ] {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (mut app, mut rx) = app_with(&url, &pw);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 15, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    assert_eq!(rows_of(&mut app, &mut rx, &format!("SELECT * FROM {s}.p")).await, 1);
    let console = app.tabs.active_index();
    // Three keys reference the row: which one is asked.
    let said = follow(&mut app, &mut rx, console, 0, "id", 'r', Some("c_pid_fkey")).await.refused();
    assert_eq!(
        said,
        "The rows that reference this one cannot be found exactly: the key's columns compare otherwise than the \
         columns they reference (another collation or type)"
    );
    for (key, want) in [("c_n_fkey", "n = 1"), ("c_v_fkey", "v = 'x'")] {
        let (table, filter, rows, _) = follow(&mut app, &mut rx, console, 0, "id", 'r', Some(key)).await.opened();
        assert_eq!((table, filter.as_str(), rows), (format!("{s}.c"), want, 1));
    }
    // `g d` filters the parent's own column: the child's `'a'` finds the parent's `'A'`.
    assert!(app.tabs.activate(console));
    assert_eq!(rows_of(&mut app, &mut rx, &format!("SELECT * FROM {s}.c")).await, 1);
    let (table, filter, rows, _) = follow(&mut app, &mut rx, console, 0, "pid", 'd', None).await.opened();
    assert_eq!((table, filter.as_str(), rows), (format!("{s}.p"), "id = 'a'", 1));
    app.dispatch(datarig_tui::app::action::Action::Quit);
}

/// Following a key between two types on PostgreSQL (#922): the server checks a key with the
/// operator of the referenced column's type, a filter compares with the filtered column's. `g d`,
/// `g r` and `K` show exactly the rows the key joins, or are refused; keys whose types compare
/// alike are followed both ways. Makes schema `zz_follow_types_<pid>` (with the `citext`
/// extension in it) and drops it.
#[tokio::test(flavor = "multi_thread")]
async fn following_a_key_between_types_shows_the_rows_it_joins() {
    use follow_live::{Pair, wrong};
    let Some(url) = pg_url("following_a_key_between_types_shows_the_rows_it_joins") else { return };
    let pw = datarig_core::profile::dsn::parse(&url).unwrap().password.unwrap_or_default();
    let s = format!("zz_follow_types_{}", std::process::id());
    let _undo = Undo(url.clone(), vec![format!("DROP SCHEMA IF EXISTS {s} CASCADE")]);
    let pair = |name, parent, child, parents, children, open| Pair { name, parent, child, parents, children, open };
    let c = "text COLLATE \"C\"";
    let pairs = [
        pair("char_text", "char(5)", "text", "(1, 'ab')", "(1, 'ab', 1), (2, 'ab ', 1)", "d"),
        // Two deterministic collations (#921) do not make the types compare alike: `g r` is refused.
        pair(
            "char_text_coll",
            "char(5) COLLATE \"C\"",
            "text COLLATE \"POSIX\"",
            "(1, 'ab')",
            "(1, 'ab', 1), (2, 'ab ', 1)",
            "d",
        ),
        pair("dchar_dtext", "dchar", "dtext", "(1, 'ab')", "(1, 'ab', 1), (2, 'ab ', 1)", "d"),
        pair("text_char", "text", "char(5)", "(1, 'ab'), (2, 'ab   ')", "(1, 'ab', 1)", ""),
        pair("text_citext", "text", "citext", "(1, 'a'), (2, 'A')", "(1, 'a', 1)", "d"),
        pair("text_name", c, "name", "(1, repeat('a', 63)), (2, repeat('a', 64))", "(1, repeat('a', 63), 1)", "d"),
        pair(
            "name_varchar",
            "name",
            "varchar(80) COLLATE \"C\"",
            "(1, repeat('a', 63))",
            "(1, repeat('a', 63), 1), (2, repeat('a', 64), 1)",
            "d",
        ),
        // A `name` with another collation than its own "C" (#961), against a `varchar` of the
        // database's: shown exactly, or refused in words, never the server's error.
        pair(
            "name_posix_varchar",
            "name COLLATE \"POSIX\"",
            "varchar(80)",
            "(1, repeat('a', 63))",
            "(1, repeat('a', 63), 1), (2, repeat('a', 64), 1)",
            "",
        ),
        pair("varchar_name_posix", "varchar(80)", "name COLLATE \"POSIX\"", "(1, 'ab')", "(1, 'ab', 1)", ""),
        pair("f4_f8", "float4", "float8", "(1, 0.1)", "(1, 0.1::float4::float8, 1)", "d"),
        pair("f8_f4", "float8", "float4", "(1, 0.1), (2, 0.1::float4::float8)", "(1, 0.1, 2)", ""),
        pair("f4_int", "float4", "int4", "(1, 16777216)", "(1, 16777216, 1), (2, 16777217, 1)", ""),
        pair("f4_num", "float4", "numeric", "(1, 0.1)", "(1, 0.1, 1)", ""),
        pair(
            "f8_int8",
            "float8",
            "int8",
            "(1, 9007199254740992)",
            "(1, 9007199254740992, 1), (2, 9007199254740993, 1)",
            "d",
        ),
        pair("f8_num", "float8", "numeric", "(1, 0.1)", "(1, 0.1, 1), (2, 0.1000000000000000055, 1)", "d"),
        pair(
            "ts_date",
            "timestamp",
            "date",
            "(1, '2024-01-01 00:00'), (2, '2024-01-01 12:00')",
            "(1, '2024-01-01', 1)",
            "d",
        ),
        pair(
            "tstz_date",
            "timestamptz",
            "date",
            "(1, '2024-01-01 00:00'), (2, '2024-01-01 12:00')",
            "(1, '2024-01-01', 1)",
            "",
        ),
        pair("interval_time", "interval", "time", "(1, '10:00'), (2, '1 day')", "(1, '10:00', 1)", "d"),
        pair("mac8_mac", "macaddr8", "macaddr", "(1, '08:00:2b:ff:fe:01:02:03')", "(1, '08:00:2b:01:02:03', 1)", "d"),
        pair("oid_int", "oid", "int4", "(1, 4294967295)", "(1, -1, 1)", "d"),
        pair("text_varchar", "text", "varchar(50)", "(1, 'ab'), (2, 'ab ')", "(1, 'ab', 1), (2, 'ab ', 2)", "dr"),
        pair("varchar_text", "varchar(50)", "dtext", "(1, 'ab'), (2, 'ab ')", "(1, 'ab', 1), (2, 'ab ', 2)", "dr"),
        pair("char_char", "char(5)", "dchar9", "(1, 'ab')", "(1, 'ab', 1)", "dr"),
        pair("int_int8", "int4", "int8", "(1, 7)", "(1, 7, 1)", "dr"),
        pair("int8_int2", "int8", "int2", "(1, 7), (2, 70000)", "(1, 7, 1)", "dr"),
        pair("num_int", "numeric(10,2)", "int8", "(1, 7), (2, 7.5)", "(1, 7, 1)", "dr"),
        pair("f8_int", "float8", "int4", "(1, 7), (2, 7.5), (3, 1e20)", "(1, 7, 1)", "dr"),
        pair("date_ts", "date", "timestamp", "(1, '2024-01-01')", "(1, '2024-01-01 00:00', 1)", "dr"),
        pair(
            "inet_cidr",
            "inet",
            "cidr",
            "(1, '10.0.0.0/24'), (2, '10.0.0.1')",
            "(1, '10.0.0.0/24', 1), (2, '10.0.0.1', 2)",
            "dr",
        ),
        pair(
            "cidr_inet",
            "cidr",
            "inet",
            "(1, '10.0.0.0/24'), (2, '10.0.0.1')",
            "(1, '10.0.0.0/24', 1), (2, '10.0.0.1', 2)",
            "dr",
        ),
        pair("bit_varbit", "bit(5)", "varbit(9)", "(1, '10101')", "(1, '10101', 1)", "dr"),
    ];
    let mut setup = vec![
        format!("CREATE SCHEMA {s}"),
        format!("CREATE EXTENSION citext SCHEMA {s}"),
        format!("CREATE DOMAIN {s}.dchar AS char(5)"),
        format!("CREATE DOMAIN {s}.dchar9 AS char(9)"),
        format!("CREATE DOMAIN {s}.dtext0 AS text"),
        format!("CREATE DOMAIN {s}.dtext AS {s}.dtext0"),
    ];
    for p in &pairs {
        let own = |t: &str| {
            if t.starts_with('d') && t != "date" || t == "citext" { format!("{s}.{t}") } else { t.to_string() }
        };
        setup.extend([
            format!("CREATE TABLE {s}.p_{} (n int PRIMARY KEY, v {} UNIQUE)", p.name, own(p.parent)),
            format!("INSERT INTO {s}.p_{} VALUES {}", p.name, p.parents),
            format!(
                "CREATE TABLE {s}.c_{0} (id int PRIMARY KEY, v {1} UNIQUE REFERENCES {s}.p_{0} (v), pn int)",
                p.name,
                own(p.child)
            ),
            format!("INSERT INTO {s}.c_{} VALUES {}", p.name, p.children),
        ]);
    }
    for sql in setup {
        pg_clean::run_fresh(&url, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // The extension's operators are found on the search path, as where it is in `public`.
    let mut p = profile(&url);
    let sep = if url.contains('?') { '&' } else { '?' };
    p.dsn = Some(format!("{url}{sep}options=-c%20search_path%3Dpublic,{s}"));
    let (mut app, mut rx) = app_of(p, &pw);
    let id = first(&app);
    enter(&mut app);
    pump(&mut app, &mut rx, 15, |a| a.conns.get(id).is_some_and(|c| c.keys.catalog().is_some())).await;
    let mut all = Vec::new();
    for p in &pairs {
        all.extend(wrong(&mut app, &mut rx, &s, p).await);
    }
    app.dispatch(datarig_tui::app::action::Action::Quit);
    assert!(all.is_empty(), "{} wrong:\n{}", all.len(), all.join("\n"));
}
