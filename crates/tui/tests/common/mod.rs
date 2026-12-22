//! Shared headless harness for the snapshot and app-flow tests.
//!
//! Every harness uses a [`MemoryStore`] for passwords, whatever `DATARIG_SECRET_STORE`
//! says: tests never read or write the OS keychain (only the gated keychain round trip in
//! `datarig-core` does).
#![allow(dead_code)]

use datarig_core::config::Config;
use datarig_core::driver::structure::TableStructure;
use datarig_core::driver::{
    Canceller, Capabilities, ColumnMeta, ColumnOrigin, ConnectOptions, DbCommand, DbEvent, Driver, ExplainFormat,
    KeyCatalog, PingError, PingInfo, Session, SessionRole, ValueKind,
};
use datarig_core::driver::{PagingMode, TxRule};
use datarig_core::profile::ConnectionConfig;
use datarig_core::secret::{MemoryStore, SecretStore};
use datarig_core::sql::complete::{Catalog, ColumnInfo, Relation};
use datarig_core::sql::dialect::{Dialect, Language};
use datarig_i18n::Lang;
use datarig_tui::app::explorer::RowKind;
use datarig_tui::app::folder_read::{FileSystem, Kind, RealFileSystem};
use datarig_tui::app::overlay::{Overlay, OverlayKind};
use datarig_tui::app::profiles::ProfileForm;
use datarig_tui::app::{App, AppEvent, CommandLine, EventTarget, Focus, PasswordPrompt, Popup, Startup, Viewer};
use datarig_tui::screens;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// How long a test waits for the writer of the filter history or of the hidden columns: a hang
/// guard, never a measure. The app waits at most a second for them when it quits; a test that
/// waited as long would read a write still going on a busy machine (each one syncs the file to
/// disk) as one that never happened.
pub const WRITE_WAIT: Duration = Duration::from_secs(60);

/// Write the filter history held back now and wait until its writer is done ([`WRITE_WAIT`]).
pub fn flush_filter_history(app: &mut App) {
    assert!(app.flush_filter_history_within(WRITE_WAIT), "the filter history's writer never answered");
}

/// Write the hidden columns held back now and wait until their writer is done ([`WRITE_WAIT`]).
pub fn flush_table_view(app: &mut App) {
    assert!(app.flush_table_view_within(WRITE_WAIT), "the hidden columns' writer never answered");
}

/// Records a cancel request on the session's own flag and on the harness-wide one.
pub struct FakeCancel {
    pub own: Arc<AtomicBool>,
    pub any: Arc<AtomicBool>,
}
impl Canceller for FakeCancel {
    fn cancel(&self, _run: u64) {
        self.own.store(true, Ordering::SeqCst);
        self.any.store(true, Ordering::SeqCst);
    }
}

/// A session the fake driver opened: its role, options and command channel.
pub struct FakeSession {
    pub role: SessionRole,
    pub opts: ConnectOptions,
    pub cmds: UnboundedReceiver<DbCommand>,
    pub cancelled: Arc<AtomicBool>,
    /// Commands already drained from `cmds`.
    pub seen: Vec<DbCommand>,
    /// The engines each command of user text was judged on, in the order sent (`None`: sent
    /// without them), kept for the test to read; `seen` holds the commands themselves.
    pub judged: Vec<Option<datarig_core::sql::risk::mysql::Judged>>,
    /// The dialect each of those was read in, in order (`None`: not said).
    pub read_in: Vec<Option<datarig_core::sql::dialect::Dialect>>,
}

impl FakeSession {
    /// The app closed the session (its command channel is closed).
    pub fn closed(&mut self) -> bool {
        loop {
            match self.cmds.try_recv() {
                Ok(DbCommand::Judged { judged, dialect, command }) => {
                    self.judged.push(Some(judged));
                    self.read_in.push(dialect);
                    self.seen.push(*command);
                }
                Ok(c) => {
                    if c.carries_user_text() {
                        self.judged.push(None);
                        self.read_in.push(None);
                    }
                    self.seen.push(c);
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    }
}

/// A driver whose sessions are plain channels, one per `connect`, kept for the test to read.
#[derive(Clone, Default)]
pub struct FakeDriver {
    pub sessions: Arc<Mutex<Vec<FakeSession>>>,
    pub any_cancel: Arc<AtomicBool>,
    /// The password each `connect` was given, in order.
    pub passwords: Arc<Mutex<Vec<String>>>,
    /// Without `Capabilities::structure` (as a driver that cannot read a table's structure):
    /// an open table shows its columns from the completion catalog.
    pub no_structure: Arc<AtomicBool>,
    /// With `Capabilities::routines` (a driver that lists a schema's procedures and functions).
    pub routines: Arc<AtomicBool>,
    /// Without `Capabilities::ddl` (as a driver that cannot show an object's DDL).
    pub no_ddl: Arc<AtomicBool>,
    /// Without `Capabilities::explain` (as a driver that cannot produce a statement's plan).
    pub no_explain: Arc<AtomicBool>,
    /// A MySQL driver's plan format and edits (MySQL's tree until a session's facts say
    /// otherwise, `engine::said_words`). Set before the app reads the driver.
    pub mysql: Arc<AtomicBool>,
    /// Without `Capabilities::manual_commit` (as a driver that cannot commit by hand).
    pub no_manual: Arc<AtomicBool>,
    /// With `Capabilities::monitor` (a driver that opens monitor sessions).
    pub monitor: Arc<AtomicBool>,
}

/// What a session on a PostgreSQL server of version `17.2` reached directly found it to be.
pub fn pg_facts() -> Arc<datarig_core::engine::ServerFacts> {
    use datarig_core::engine::{EngineFacts, Fact, PgFacts, ServerFacts, Topology, Version, Why};
    Arc::new(ServerFacts {
        version: Fact::Known(Version::new(17, 2, 0)),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail: EngineFacts::Postgres(PgFacts::default()),
    })
}

/// Whether tab `index` is judged by what a session found its server to be
/// (`Rules::Server`), on profile `profile` (the tab is bound to it first).
pub fn judged_by_facts(h: &mut Harness, index: usize, profile: datarig_core::profile::ProfileId) -> bool {
    let tab = h.app.tabs.iter().nth(index).expect("tab").id;
    h.app.tabs.bind(tab, Some(profile));
    match h.app.rules(tab) {
        datarig_core::engine::Rules::Server { .. } => true,
        datarig_core::engine::Rules::Unbound | datarig_core::engine::Rules::Expected { .. } => false,
    }
}

/// What a test connection to a PostgreSQL server of version `17.2` says of it.
pub fn pg_identity() -> datarig_core::engine::PingIdentity {
    use datarig_core::engine::{EngineId, Fact, PingIdentity, Version};
    PingIdentity { engine: Fact::Known(EngineId::Postgres), version: Fact::Known(Version::new(17, 2, 0)) }
}

impl Driver for FakeDriver {
    fn engines(&self) -> &'static [datarig_core::engine::EngineId] {
        datarig_core::engine::EngineId::ALL
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            server_paging: true,
            introspection: true,
            key_metadata: true,
            contexts: true,
            structure: !self.no_structure.load(Ordering::SeqCst),
            routines: self.routines.load(Ordering::SeqCst),
            ddl: !self.no_ddl.load(Ordering::SeqCst),
            explain: (!self.no_explain.load(Ordering::SeqCst)).then(|| match self.mysql.load(Ordering::SeqCst) {
                true => ExplainFormat::MySqlTree,
                false => ExplainFormat::PostgresJson,
            }),
            reads_held_to_end: self.mysql.load(Ordering::SeqCst),
            export: true,
            manual_commit: !self.no_manual.load(Ordering::SeqCst),
            edit: Some(match self.mysql.load(Ordering::SeqCst) {
                true => datarig_core::driver::EditFormat::MySql(Default::default()),
                false => datarig_core::driver::EditFormat::Postgres,
            }),
            monitor: self.monitor.load(Ordering::SeqCst),
        }
    }

    fn connect(
        &self,
        cfg: &ConnectionConfig,
        role: SessionRole,
        opts: ConnectOptions,
        _events: UnboundedSender<DbEvent>,
    ) -> Session {
        self.passwords.lock().unwrap().push(cfg.password.clone());
        let (tx, cmds) = unbounded_channel();
        let own = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(FakeCancel { own: own.clone(), any: self.any_cancel.clone() });
        self.sessions.lock().unwrap().push(FakeSession {
            role,
            opts,
            cmds,
            cancelled: own,
            seen: Vec::new(),
            judged: Vec::new(),
            read_in: Vec::new(),
        });
        Session::new(self.capabilities(), role, tx, cancel)
    }

    fn ping(
        &self,
        _cfg: &ConnectionConfig,
        _timeout: Duration,
        _dialer: Option<datarig_core::transport::DialerRef>,
    ) -> futures::future::BoxFuture<'static, Result<PingInfo, PingError>> {
        Box::pin(async { Err(PingError::Failed("fake driver".into())) })
    }
}

/// A keychain that is slow on purpose: `set` waits until [`GatedStore::open`] (the OS asking the
/// user for permission). `forgetful` makes it give back another password than the one stored.
///
/// The password move waits in `set` on a blocking thread, and a test runtime waits for its
/// blocking threads when it shuts down. So a test that holds the gate shut keeps an
/// [`OpenOnDrop`] ([`GatedStore::open_on_drop`]): a failed assertion opens the gate while it
/// unwinds and the test fails instead of hanging. As a last resort `set` gives up after
/// [`GATE_LIMIT`] with an error.
#[derive(Default)]
pub struct GatedStore {
    pub inner: MemoryStore,
    gate: std::sync::Mutex<Gate>,
    wake: std::sync::Condvar,
    pub forgetful: bool,
}

#[derive(Default)]
struct Gate {
    open: bool,
    /// `set` calls waiting at the gate right now.
    held: usize,
}

/// How long a `set` waits at a shut gate before it fails.
pub const GATE_LIMIT: Duration = Duration::from_secs(30);

impl GatedStore {
    /// Gives back another password than the one it was given (once something is stored).
    pub fn forgetful() -> Self {
        Self { forgetful: true, ..Self::default() }
    }

    pub fn open(&self) {
        self.gate.lock().unwrap().open = true;
        self.wake.notify_all();
    }

    /// Opens the gate when dropped (see the type's docs).
    pub fn open_on_drop(self: &Arc<Self>) -> OpenOnDrop {
        OpenOnDrop(self.clone())
    }

    /// Wait until a `set` is held at the shut gate (at most [`GATE_LIMIT`]).
    pub fn wait_until_held(&self) {
        let gate = self.gate.lock().unwrap();
        let (gate, _) = self.wake.wait_timeout_while(gate, GATE_LIMIT, |g| g.held == 0).unwrap();
        assert!(gate.held > 0, "nothing reached the keychain within {GATE_LIMIT:?}");
    }
}

/// Opens its [`GatedStore`]'s gate when dropped.
pub struct OpenOnDrop(Arc<GatedStore>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// A scratch directory `<tmp>/datarig-<tag>-<pid>` with a `config.toml` of `body` that still
/// holds a plaintext password, removed on drop. The launch-time move of that password to the
/// keychain rewrites the file from its own thread once the store answers, even after the test
/// is done with the app (a real quit ends the process first). Drop this after the store is
/// released: it waits (up to [`MOVE_LIMIT`]) for that rewrite before removing the directory,
/// which would otherwise be written again and left behind.
pub struct MovingConfig {
    pub dir: std::path::PathBuf,
    pub path: std::path::PathBuf,
}

/// How long [`MovingConfig`] waits for the move to rewrite the file.
pub const MOVE_LIMIT: Duration = Duration::from_secs(5);

impl MovingConfig {
    pub fn new(tag: &str, body: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("datarig-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, body).unwrap();
        Self { dir, path }
    }
}

impl Drop for MovingConfig {
    fn drop(&mut self) {
        let t = Instant::now();
        let moving = |p: &std::path::Path| std::fs::read_to_string(p).is_ok_and(|s| s.contains("password ="));
        while moving(&self.path) && t.elapsed() < MOVE_LIMIT {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl SecretStore for GatedStore {
    fn get(&self, account: &str) -> Result<Option<String>, datarig_core::secret::Unavailable> {
        if self.forgetful && self.inner.get(account)?.is_some() {
            return Ok(Some("not what was stored".into()));
        }
        self.inner.get(account)
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), datarig_core::secret::Unavailable> {
        let mut gate = self.gate.lock().unwrap();
        gate.held += 1;
        self.wake.notify_all();
        let (mut gate, _) = self.wake.wait_timeout_while(gate, GATE_LIMIT, |g| !g.open).unwrap();
        gate.held -= 1;
        if !gate.open {
            return Err(datarig_core::secret::Unavailable("the test never opened the keychain gate".into()));
        }
        drop(gate);
        self.inner.set(account, secret)
    }
    fn delete(&self, account: &str) -> Result<bool, datarig_core::secret::Unavailable> {
        self.inner.delete(account)
    }
}

/// A system clipboard that records what it was given (`broken`: it cannot be opened) and
/// holds text to read (the last text given, or [`FakeClipboard::hold`]), counting the reads.
#[derive(Clone, Default)]
pub struct FakeClipboard {
    pub texts: Arc<Mutex<Vec<String>>>,
    pub broken: bool,
    pub content: Arc<Mutex<Option<String>>>,
    pub reads: Arc<Mutex<usize>>,
}

impl datarig_tui::clipboard::SystemClipboard for FakeClipboard {
    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.texts.lock().unwrap().push(text.to_string());
        *self.content.lock().unwrap() = Some(text.to_string());
        Ok(())
    }
    fn get_text(&mut self) -> Result<String, String> {
        *self.reads.lock().unwrap() += 1;
        self.content.lock().unwrap().clone().ok_or_else(|| "the clipboard is empty".to_string())
    }
}

impl FakeClipboard {
    /// Use it as `h`'s system clipboard, with an environment that has only `env` (no SSH, no
    /// tmux unless given).
    pub fn attach(h: &mut Harness, broken: bool, env: &'static [(&'static str, &'static str)]) -> FakeClipboard {
        let c = FakeClipboard { broken, ..FakeClipboard::default() };
        let open = c.clone();
        h.app.set_clipboard(Arc::new(move || {
            if open.broken {
                Err("no display".to_string())
            } else {
                Ok(Box::new(open.clone()) as Box<dyn datarig_tui::clipboard::SystemClipboard>)
            }
        }));
        h.app.set_env_lookup(Arc::new(move |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())));
        c
    }

    /// The last text copied to it.
    pub fn last(&self) -> Option<String> {
        self.texts.lock().unwrap().last().cloned()
    }

    /// Every text copied to it, in order.
    pub fn all(&self) -> Vec<String> {
        self.texts.lock().unwrap().clone()
    }

    /// Put `text` on it, as another program would.
    pub fn hold(&self, text: &str) {
        *self.content.lock().unwrap() = Some(text.to_string());
    }

    /// How many times it was read.
    pub fn read_count(&self) -> usize {
        *self.reads.lock().unwrap()
    }
}

/// A clock that only moves when a test says so (idle paging countdowns in snapshots and
/// flows never depend on how fast the tests run).
#[derive(Clone)]
pub struct FakeClock {
    base: Instant,
    offset: Arc<Mutex<Duration>>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self { base: Instant::now(), offset: Arc::new(Mutex::new(Duration::ZERO)) }
    }

    pub fn now(&self) -> Instant {
        self.base + *self.offset.lock().unwrap()
    }

    pub fn advance(&self, d: Duration) {
        *self.offset.lock().unwrap() += d;
    }
}

/// `App::new` as the binary makes it, minus the terminal: the icons question is never asked
/// (`icons = auto` draws text marks), the terminal's background is never asked, the clock is
/// a [`FakeClock`] and the time of day (a run's hint says when it ended) is 14:03.
///
/// Colors: with the default theme (`terminal`, no `theme` in `cfg`) the frames are drawn with
/// `dark`, so tests that compare colors compare RGB tokens (`theme::DARK.*`) whatever the default
/// is. Only what is drawn changes: `theme_name` stays the default, so nothing of it is saved.
/// Tests of themes set `theme` in their config (or call `set_theme`).
pub fn new_app(cfg: &Config, lang: Lang) -> App {
    new_app_with_clock(cfg, lang).0
}

pub fn new_app_with_clock(cfg: &Config, lang: Lang) -> (App, FakeClock) {
    let mut app = App::new(cfg, None, lang);
    // No tips, so screens pin what they are about; the tests of tips show them. Nor What's new
    // at launch (its own tests show it).
    app.tips.paused = true;
    app.whats_new_paused = true;
    if cfg.theme == datarig_core::theme::DEFAULT {
        app.theme = Arc::new(datarig_tui::theme::DARK);
    }
    // A session over SSH reads as local: the suite behaves the same wherever it runs (tests
    // of remote sessions say so themselves).
    app.set_env_lookup(Arc::new(|k: &str| match k {
        "SSH_TTY" | "SSH_CONNECTION" => None,
        _ => std::env::var(k).ok(),
    }));
    let clock = FakeClock::new();
    let c = clock.clone();
    app.set_clock(Arc::new(move || c.now()));
    app.set_time_of_day(Arc::new(|| (14, 3)));
    // The wall clock moves with the fake clock, from a fixed moment.
    let (c, start) = (clock.clone(), clock.now());
    app.set_wall_clock(Arc::new(move || {
        std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000) + c.now().duration_since(start)
    }));
    (app, clock)
}

/// Pin a screen rendered in `lang` (`$term`: a drawn terminal, or a reference to one). An
/// English screen is an insta snapshot named `$name`. A screen in another language is checked
/// against its catalog instead ([`check_localized`]): the repository keeps no UI text in another
/// language outside `crates/i18n/locales/`.
#[macro_export]
macro_rules! assert_screen {
    ($name:expr, $lang:expr, $term:expr) => {{
        let name: String = $name.to_string();
        let term = $term;
        let backend = term.backend();
        if $lang == datarig_i18n::Lang::En {
            $crate::common::remember_english(&name, backend.buffer());
            insta::assert_snapshot!(name, backend);
        } else {
            $crate::common::check_localized(&name, $lang, backend.buffer());
        }
    }};
}

thread_local! {
    /// The English screens [`assert_screen!`] pinned in this test so far, by snapshot name.
    static ENGLISH_SCREENS: std::cell::RefCell<std::collections::HashMap<String, String>> =
        Default::default();
}

/// Every row of `buf` as text, one line each.
pub fn buffer_text(buf: &Buffer) -> String {
    (0..buf.area.height).map(|y| row_text(buf, y)).collect::<Vec<_>>().join("\n")
}

pub fn remember_english(name: &str, buf: &Buffer) {
    ENGLISH_SCREENS.with(|m| m.borrow_mut().insert(name.to_string(), buffer_text(buf)));
}

/// A screen in `lang` (snapshot name `name`, with the language's code where the English one has
/// `en`), checked against the catalogs:
/// * no catalog text the language translates is left in English on it;
/// * every catalog text of two words or more the English screen of the same name shows, this one
///   shows in `lang`: whole, cut short with `…`, or wrapped over several lines;
/// * something of the language is on it.
pub fn check_localized(name: &str, lang: Lang, buf: &Buffer) {
    use datarig_i18n::Label;
    let screen = buffer_text(buf);
    let translated = |l: &Label| l.text(Lang::En) != l.text(lang);
    for l in Label::ALL.iter().filter(|l| translated(l)) {
        let en = l.text(Lang::En);
        assert!(
            en.split_whitespace().count() < 2 || !has_words(&screen, en),
            "{name}: “{en}” ({}) is in English on a {lang:?} screen:\n{screen}",
            l.key()
        );
    }
    let tag = format!("_{lang:?}").to_lowercase();
    let english = match name.rfind(&format!("{tag}_")) {
        Some(i) => format!("{}_en{}", &name[..i], &name[i + tag.len()..]),
        None => name.strip_suffix(&tag).map(|n| format!("{n}_en")).unwrap_or_default(),
    };
    let mut expected = 0;
    if let Some(en_screen) = ENGLISH_SCREENS.with(|m| m.borrow().get(&english).cloned()) {
        for l in Label::ALL.iter().filter(|l| translated(l)) {
            let (en, text) = (l.text(Lang::En), l.text(lang));
            if en.split_whitespace().count() < 2 || !has_words(&en_screen, en) {
                continue;
            }
            expected += 1;
            assert!(
                shown(&screen, text),
                "{name}: “{text}” ({}; “{en}” on {english}) is not on the screen:\n{screen}",
                l.key()
            );
        }
    }
    assert!(
        expected > 0 || Label::ALL.iter().any(|l| translated(l) && screen.contains(l.text(lang))),
        "{name}: nothing of the {lang:?} catalog on the screen:\n{screen}"
    );
}

/// `text` is on `screen` with no letter or digit right before or after it.
fn has_words(screen: &str, text: &str) -> bool {
    screen.match_indices(text).any(|(i, _)| {
        let before = screen[..i].chars().next_back();
        let after = screen[i + text.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// `text` is on `screen`: whole, cut to fit (two characters or more, then `…`; a cut right after
/// a space keeps the space), or wrapped (each of its words is there).
fn shown(screen: &str, text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let cut = |n: usize| {
        let head: String = chars[..n].iter().collect();
        screen.contains(&format!("{}…", head.trim_end())) || screen.contains(&format!("{head}…"))
    };
    screen.contains(text)
        || (2..chars.len()).any(cut)
        || (text.contains(' ') && text.split_whitespace().all(|w| screen.contains(w)))
}

/// A Korean UI text, from the Korean catalog (`crates/i18n/locales/ko/`): the tests hold no Korean
/// text of their own.
pub fn ko(l: datarig_i18n::Label) -> &'static str {
    l.text(Lang::Ko)
}

/// A Korean message with its values filled in, from the Korean catalog.
pub fn ko_msg(m: &datarig_i18n::Msg) -> String {
    datarig_i18n::I18n::new(Lang::Ko).msg(m).to_string()
}

/// The example statements the tests' first console holds (the harness's console on the test
/// DB profile starts with them, the cursor on the first `SELECT`).
pub const SAMPLE_SQL: &str = "-- datarig 🐘  Ctrl+E: run the statement under the cursor
SELECT * FROM shop.users WHERE id <= 8;

SELECT u.name, o.status, o.total_amount
FROM shop.orders o
JOIN shop.users u ON u.id = o.user_id
WHERE o.status = 'paid';

SELECT * FROM analytics.events;

SELECT * FROM analytics.events ORDER BY created_at DESC;

SELECT analytics.slow(30);

SELECT $$a body; with a semicolon$$ AS dollar, 'it''s; fine' AS quoted;
";

/// A config with the one test DB profile (`local-pg`); there is no built-in default any more.
pub fn test_db_config() -> Config {
    Config { connections: vec![datarig_core::profile::ConnectionConfig::test_db()], ..Config::default() }
}

pub struct Harness {
    pub app: App,
    /// Sessions the app opened through the fake driver (`with_config` harnesses only).
    pub driver: FakeDriver,
    /// Some session was asked to cancel.
    pub cancelled: Arc<AtomicBool>,
    pub store: Arc<MemoryStore>,
    /// The app's clock (`clock.advance` + `tick()` run its timers).
    pub clock: FakeClock,
}

/// The row is in the explorer's Connections section (below its head).
fn in_connections(kind: &RowKind) -> bool {
    matches!(
        kind,
        RowKind::Folder(_)
            | RowKind::Profile(_)
            | RowKind::ProfileError(_)
            | RowKind::Database(..)
            | RowKind::DatabasesNote(_)
            | RowKind::DatabaseNote(..)
            | RowKind::Node(..)
            | RowKind::AuxNode(..)
    )
}

/// Whether the fake driver stands in for driver name `name`: every name an engine of the registry
/// serves (its key or an alias), never one no engine serves.
fn serves(name: &str) -> bool {
    datarig_core::engine::expected(name).named().is_some()
}

impl Harness {
    /// Connecting to the test DB profile (`local-pg`) in the workspace: its node open, the
    /// first tab on it, the editor focused (feed `Connected` next).
    pub fn new(lang: Lang) -> Self {
        Self::with_config(&test_db_config(), lang)
    }

    pub fn with_config(cfg: &Config, lang: Lang) -> Self {
        Self::with_driver(cfg, lang, FakeDriver::default())
    }

    /// [`Harness::with_config`] with `driver` as the fake driver (one set up as MySQL's, say).
    pub fn with_driver(cfg: &Config, lang: Lang, driver: FakeDriver) -> Self {
        let (mut app, clock) = new_app_with_clock(cfg, lang);
        let store = Arc::new(MemoryStore::new());
        app.set_secret_store(store.clone() as Arc<dyn SecretStore>);
        let fake = driver.clone();
        app.set_drivers(Arc::new(move |name: &str| serves(name).then(|| Arc::new(fake.clone()) as Arc<dyn Driver>)));
        app.attach_workspace(SAMPLE_SQL);
        // The first statement.
        if app.tabs.len() == 1 {
            app.tab_mut().editor.row = 1;
        }
        let cancelled = driver.any_cancel.clone();
        Harness { app, driver, cancelled, store, clock }
    }

    /// The startup flow (`App::launch`) with `store` as the keychain. No session is attached:
    /// connection attempts are recorded (`connecting()`) but not made, and tests answer them with
    /// `db(DbEvent::Connected | ConnectFailed)`.
    pub fn launched(cfg: &Config, lang: Lang, store: Arc<MemoryStore>, startup: Startup) -> Self {
        let (mut app, clock) = new_app_with_clock(cfg, lang);
        app.set_secret_store(store.clone() as Arc<dyn SecretStore>);
        app.launch(startup);
        let driver = FakeDriver::default();
        Harness { app, cancelled: driver.any_cancel.clone(), driver, store, clock }
    }

    /// Sessions open through the fake driver from now on (headless: the test feeds their
    /// events).
    pub fn with_fake_driver(mut self) -> Self {
        let fake = self.driver.clone();
        self.app
            .set_drivers(Arc::new(move |name: &str| serves(name).then(|| Arc::new(fake.clone()) as Arc<dyn Driver>)));
        self
    }

    /// The binary's startup (`App::start` with an event channel), to be called inside a Tokio
    /// runtime: the launch-time password move runs in the background with `store` as the
    /// keychain. Background events arrive on the returned receiver; feed them to
    /// `app.on_app_event`. `store` here is a fresh `MemoryStore` the app does not use.
    pub fn started(
        cfg: &Config,
        lang: Lang,
        store: Arc<dyn SecretStore>,
        startup: Startup,
    ) -> (Self, UnboundedReceiver<AppEvent>) {
        let (mut app, clock) = new_app_with_clock(cfg, lang);
        app.set_secret_store(store);
        let (tx, rx) = unbounded_channel();
        app.start(tx, startup);
        let driver = FakeDriver::default();
        let h =
            Harness { app, cancelled: driver.any_cancel.clone(), driver, store: Arc::new(MemoryStore::new()), clock };
        (h, rx)
    }

    /// Name of the `last_used` profile.
    pub fn last_used_name(&self) -> Option<String> {
        let id = self.app.last_used?;
        self.app.profiles.iter().find(|p| p.id == id).map(|p| p.name.clone())
    }

    /// Keychain account of the profile named `name`.
    pub fn account(&self, name: &str) -> String {
        self.app.profiles.iter().find(|p| p.name == name).expect("profile").id.account()
    }

    /// Whole screen as text, one line per row.
    pub fn screen(&mut self, w: u16, h: u16) -> String {
        let t = self.draw(w, h);
        (0..h).map(|y| row_text(t.backend().buffer(), y)).collect::<Vec<_>>().join("\n")
    }

    /// Connected, schemas listed, catalog loaded (as the driver would report it).
    pub fn connected(lang: Lang) -> Self {
        Self::connected_with(&test_db_config(), lang)
    }

    /// [`Harness::connected`] with `cfg` as the configuration.
    pub fn connected_with(cfg: &Config, lang: Lang) -> Self {
        let mut h = Self::with_config(cfg, lang);
        h.db(DbEvent::Connected);
        h.db(DbEvent::Schemas(Ok(vec!["analytics".into(), "public".into(), "shop".into()])));
        h.db(DbEvent::Catalog(Ok(catalog())));
        // The explorer's node is open, so it asked for the server's databases:
        // the answer is the profile's own only, and the request is not the test's.
        if h.sent().iter().any(|c| matches!(c, DbCommand::LoadDatabases)) {
            h.db(DbEvent::Databases(Ok(vec!["datarig".into()])));
        }
        h
    }

    pub fn db(&mut self, ev: DbEvent) {
        self.app.on_db_event(ev);
    }

    /// A driver event of the metadata session of profile `name` (its current attempt).
    pub fn meta_db(&mut self, name: &str, ev: DbEvent) {
        let id = self.app.profiles.iter().find(|p| p.name == name).expect("profile").id;
        let generation = self.app.conns.get(id).map_or(0, |c| c.generation);
        self.app.on_app_event(AppEvent::Db { target: EventTarget::Meta(id), generation, ev });
    }

    pub fn key_mod(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let k = KeyEvent { code, modifiers, kind: KeyEventKind::Press, state: KeyEventState::NONE };
        self.event(Event::Key(k));
    }

    /// Hand `ev` to the app, then the answers of the folder reads, the grid searches and the
    /// clipboard reads it started (all run on workers; tests that look at one still out use
    /// `app.handle_event`).
    pub fn event(&mut self, ev: Event) {
        self.app.handle_event(ev);
        self.app.pump_folder_reads(Duration::from_secs(30));
        self.app.pump_grid_search(Duration::from_secs(30));
        self.app.pump_clipboard_reads(Duration::from_secs(30));
    }

    /// A mouse event at (x, y), no modifiers.
    pub fn mouse(&mut self, kind: ratatui::crossterm::event::MouseEventKind, x: u16, y: u16) {
        self.mouse_mod(kind, x, y, KeyModifiers::NONE);
    }

    /// A mouse event at (x, y) with `modifiers` held.
    pub fn mouse_mod(
        &mut self,
        kind: ratatui::crossterm::event::MouseEventKind,
        x: u16,
        y: u16,
        modifiers: KeyModifiers,
    ) {
        use ratatui::crossterm::event::MouseEvent;
        self.event(Event::Mouse(MouseEvent { kind, column: x, row: y, modifiers }));
    }

    /// Press the left button at `from`, drag through `path`, release at the last point.
    pub fn drag(&mut self, from: (u16, u16), path: &[(u16, u16)]) {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        self.mouse(MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        for &(x, y) in path {
            self.mouse(MouseEventKind::Drag(MouseButton::Left), x, y);
        }
        let last = path.last().copied().unwrap_or(from);
        self.mouse(MouseEventKind::Up(MouseButton::Left), last.0, last.1);
    }

    pub fn key(&mut self, code: KeyCode) {
        self.key_mod(code, KeyModifiers::NONE);
    }

    pub fn key_kind(&mut self, code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) {
        self.event(Event::Key(KeyEvent { code, modifiers, kind, state: KeyEventState::NONE }));
    }

    /// Move the app's clock by `d` and run its timers at the new time.
    pub fn advance(&mut self, d: Duration) {
        self.clock.advance(d);
        self.app.on_tick(self.clock.now());
    }

    /// The dialog (or the status bar's question) that opened by itself has been on screen a
    /// moment: as from a frame now, the clock moved on by `ARM_DELAY` (no timer run), so it
    /// takes keys.
    pub fn seen(&mut self) {
        let now = self.clock.now();
        self.app.overlays.top_drawn(now);
        self.app.status_ask_drawn(now);
        self.clock.advance(datarig_tui::app::overlay::ARM_DELAY);
    }

    /// Let debounce timers (auto-completion) fire.
    pub fn settle(&mut self) {
        self.app.on_tick(Instant::now() + Duration::from_secs(1));
    }

    /// Type text without Shift handling tricks (for non-ASCII input).
    pub fn type_text(&mut self, s: &str) {
        for c in s.chars() {
            self.key_mod(KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    // ── state accessors (tests look at dialogs only through these) ──────────

    /// Kind of the dialog that has the keyboard, if any.
    pub fn overlay_kind(&self) -> Option<OverlayKind> {
        self.app.overlays.top().map(Overlay::kind)
    }

    /// The `:` command line (`command(text)` runs something through it).
    pub fn cmdline(&self) -> Option<&CommandLine> {
        self.app.overlays.command_line()
    }

    /// The profile form being edited.
    pub fn form(&self) -> &ProfileForm {
        self.app.overlays.form().expect("profile form open")
    }

    /// The profile form is open.
    pub fn form_open(&self) -> bool {
        self.app.overlays.form().is_some()
    }

    pub fn prompt(&self) -> Option<&PasswordPrompt> {
        self.app.overlays.prompt()
    }

    pub fn viewer(&self) -> Option<&Viewer> {
        self.app.overlays.viewer()
    }

    /// Index of the explorer's cursor (row 0 is "＋ New connection").
    pub fn selected(&self) -> usize {
        self.app.explorer_selected()
    }

    /// The explorer's rows as text: the Connections section's head `[connections]`, folders
    /// `name/`, profiles by name, error lines `!`, tunnel presets `~name`, environments `%name`
    /// (the profiles under either `@name`), databases `db:name` (the profile's own `db:name*`),
    /// notes `(note)`, schema nodes by their label, each indented by its depth; the rows of the
    /// Connections section by their depth within it (one less), as the other sections' rows
    /// are by theirs below their heads' level.
    pub fn rows(&self) -> Vec<String> {
        self.app
            .explorer_rows()
            .into_iter()
            .map(|r| {
                let text = match &r.kind {
                    RowKind::NewConnection => "+".to_string(),
                    RowKind::ConnectionsHeader => "[connections]".to_string(),
                    RowKind::Folder(f) => format!("{}/", f.name()),
                    RowKind::Profile(id) => self.app.profile(*id).map(|p| p.name.clone()).unwrap_or_default(),
                    RowKind::ProfileError(_) => "!".to_string(),
                    RowKind::Node(id, n) => {
                        let terms = self
                            .app
                            .profile(*id)
                            .map_or(datarig_core::engine::ObjectTerms::Tables, |p| {
                                p.expected().language().engine().spec().catalogue.object_terms()
                            });
                        self.app.conns.get(*id).map(|c| c.tree.label(*n, &self.app.i18n, terms).0).unwrap_or_default()
                    }
                    // Databases: `db:name`, the profile's own `db:name*`.
                    RowKind::Database(id, None) => format!("db:{}*", self.app.own_database(*id)),
                    RowKind::Database(_, Some(db)) => format!("db:{db}"),
                    RowKind::DatabasesNote(_) | RowKind::DatabaseNote(..) => "(note)".to_string(),
                    RowKind::AuxNode(id, db, n) => {
                        let terms = self
                            .app
                            .profile(*id)
                            .map_or(datarig_core::engine::ObjectTerms::Tables, |p| {
                                p.expected().language().engine().spec().catalogue.object_terms()
                            });
                        self.app
                            .conns
                            .aux(*id, db)
                            .map(|a| a.tree.label(*n, &self.app.i18n, terms).0)
                            .unwrap_or_else(|| "Loading…".to_string())
                    }
                    RowKind::ScriptsHeader => "[saved queries]".to_string(),
                    RowKind::ScriptFolder(p) => format!("{}/", datarig_core::scripts::display_name(p, true)),
                    RowKind::Script(p) => datarig_core::scripts::display_name(p, false).to_string(),
                    RowKind::ScriptsEmpty => "(none)".to_string(),
                    // Tunnels: `~name` (its error line `!`), its profiles `@name`.
                    RowKind::TunnelsHeader => "[tunnels]".to_string(),
                    RowKind::Tunnel(id) => {
                        format!("~{}", self.app.preset(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    RowKind::TunnelError(_) => "!".to_string(),
                    RowKind::TunnelUser(_, id) => {
                        format!("@{}", self.app.profile(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    RowKind::TunnelsEmpty => "(no tunnels)".to_string(),
                    // Environments: `%name`, its profiles `@name`, the presets' row.
                    RowKind::EnvironmentsHeader => "[environments]".to_string(),
                    RowKind::Environment(id) => {
                        format!("%{}", self.app.environment(*id).map(|e| e.name.clone()).unwrap_or_default())
                    }
                    RowKind::EnvironmentUser(_, id) => {
                        format!("@{}", self.app.profile(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    RowKind::EnvironmentPresets => "(add presets)".to_string(),
                    RowKind::DefaultRules => "(default rules)".to_string(),
                    RowKind::DefaultRulesUser(id) => {
                        format!("@{}", self.app.profile(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    // Session presets: `$name` (its problem's line `!`), its profiles `@name`.
                    RowKind::SessionsHeader => "[startup sql]".to_string(),
                    RowKind::Session(id) => {
                        format!("${}", self.app.session_preset(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    RowKind::SessionError(_) => "!".to_string(),
                    RowKind::SessionUser(_, id) => {
                        format!("@{}", self.app.profile(*id).map(|p| p.name.clone()).unwrap_or_default())
                    }
                    RowKind::SessionsEmpty => "(no startup sql)".to_string(),
                };
                let inside = usize::from(in_connections(&r.kind));
                assert!(r.depth >= inside, "a Connections row below its head: {:?}", r.kind);
                format!("{}{text}", "  ".repeat(r.depth.saturating_sub(inside)))
            })
            .collect()
    }

    /// The explorer's line under the cursor, whole (indentation, arrow, icons, marks and
    /// details; the explorer cuts it at its width).
    pub fn explorer_line(&mut self) -> String {
        let rows = self.app.explorer_rows();
        rows.get(self.selected()).map(|r| self.app.explorer_line_text(r)).unwrap_or_default()
    }

    /// Move the explorer's cursor down (`j`) until its line contains `text`.
    pub fn goto(&mut self, text: &str) {
        for _ in 0..300 {
            if self.explorer_line().contains(text) {
                return;
            }
            let before = self.selected();
            self.keys("j");
            if self.selected() == before {
                break;
            }
        }
        let rows = self.app.explorer_rows();
        let all: Vec<String> = rows.iter().map(|r| self.app.explorer_line_text(r)).collect();
        panic!("no explorer line with {text:?} below the cursor:\n{}", all.join("\n"));
    }

    /// A right click on the explorer row the harness shows as `text` (trimmed), drawn at
    /// 120x40 first so that the explorer's area is known (the list is not scrolled).
    pub fn right_click_row(&mut self, text: &str) {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        self.draw(120, 40);
        let i = self.rows().iter().position(|r| r.trim() == text);
        let i = i.unwrap_or_else(|| panic!("no {text:?} in {:?}", self.rows())) as u16;
        let area = self.app.explorer.area;
        assert!(i < area.height, "{text:?} is off screen");
        self.mouse(MouseEventKind::Down(MouseButton::Right), area.x + 4, area.y + i);
    }

    /// Run the open menu's item `label`: type it (the menu's filter) and press Enter. The item
    /// must be the one selected then.
    pub fn menu_pick(&mut self, label: &str) {
        self.type_text(label);
        let m = self.app.overlays.menu().expect("a menu");
        let selected = self.app.menu_lines().get(m.selected).map(|(_, l, _)| l.to_string());
        assert_eq!(selected.as_deref(), Some(label), "{:?}", self.menu_labels());
        self.key(KeyCode::Enter);
    }

    /// The labels of the open context menu's items.
    pub fn menu_labels(&self) -> Vec<String> {
        self.app.menu_rows().into_iter().map(|(label, _)| label.to_string()).collect()
    }

    /// Focus the explorer and put its cursor on the profile named `name`.
    pub fn explore(&mut self, name: &str) {
        self.app.focus = Focus::Tree;
        let rows = self.app.explorer_rows();
        let i = rows
            .iter()
            .position(
                |r| matches!(r.kind, RowKind::Profile(id) if self.app.profile(id).is_some_and(|p| p.name == name)),
            )
            .unwrap_or_else(|| panic!("no profile {name} in {:?}", self.rows()));
        self.app.explorer.select(&rows, i);
    }

    /// The latest connection attempt in progress: the profile's name and whether a password
    /// was sent.
    pub fn connecting(&self) -> Option<(String, bool)> {
        self.app.conns.attempt().map(|c| (c.name.clone(), c.had_password))
    }

    /// The error line of profile `name`'s node, if it failed.
    pub fn node_error(&self, name: &str) -> Option<String> {
        let id = self.app.profiles.iter().find(|p| p.name == name)?.id;
        self.app.conns.get(id)?.error.as_ref().map(|e| e.render(&self.app.i18n).to_string())
    }

    /// Completion popup of the editor.
    pub fn popup(&self) -> Option<&Popup> {
        self.app.tab().popup.as_ref()
    }

    /// Ctrl+K, type `text` (a command or an action search), Enter.
    pub fn command(&mut self, text: &str) {
        self.ctrl('k');
        assert!(self.cmdline().is_some(), "command line opened");
        self.type_text(text);
        self.key(KeyCode::Enter);
    }

    pub fn ping(&mut self, result: Result<datarig_core::driver::PingInfo, datarig_core::driver::PingError>) {
        let seq = self.app.conn_test.as_ref().expect("a test is running").seq;
        self.app.on_app_event(AppEvent::Ping { seq, result });
    }

    pub fn ctrl(&mut self, c: char) {
        self.key_mod(KeyCode::Char(c), KeyModifiers::CONTROL);
    }

    pub fn keys(&mut self, s: &str) {
        for c in s.chars() {
            let m = if c.is_ascii_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
            self.key_mod(KeyCode::Char(c), m);
        }
    }

    /// Commands sent to any session since the last call, session by session in the order they
    /// were opened.
    pub fn sent(&mut self) -> Vec<DbCommand> {
        let mut sessions = self.driver.sessions.lock().unwrap();
        let mut v = Vec::new();
        for s in sessions.iter_mut() {
            s.closed();
            v.append(&mut s.seen);
        }
        v
    }

    /// Commands sent to session `i` (in opening order) since the last call.
    pub fn sent_to(&mut self, i: usize) -> Vec<DbCommand> {
        let mut sessions = self.driver.sessions.lock().unwrap();
        let s = &mut sessions[i];
        s.closed();
        std::mem::take(&mut s.seen)
    }

    /// Roles of the sessions opened so far, in order.
    pub fn roles(&self) -> Vec<SessionRole> {
        self.driver.sessions.lock().unwrap().iter().map(|s| s.role).collect()
    }

    /// Session `i` was closed by the app.
    pub fn session_closed(&mut self, i: usize) -> bool {
        self.driver.sessions.lock().unwrap()[i].closed()
    }

    /// Session `i` was asked to cancel.
    pub fn session_cancelled(&self, i: usize) -> bool {
        self.driver.sessions.lock().unwrap()[i].cancelled.load(Ordering::SeqCst)
    }

    /// A driver event of the monitor connection of the active Monitor tab (its current
    /// generation).
    pub fn monitor_db(&mut self, ev: DbEvent) {
        let id = self.app.tab().id;
        let generation = self.app.monitor_of(id).expect("a Monitor tab").generation;
        self.app.on_app_event(AppEvent::Db { target: EventTarget::Monitor(id), generation, ev });
    }

    /// A driver event of the monitor connection of the Monitor tab at `index` (its current
    /// generation), whichever tab is active.
    pub fn monitor_db_to(&mut self, index: usize, ev: DbEvent) {
        let id = self.app.tabs.iter().nth(index).expect("tab").id;
        let generation = self.app.monitor_of(id).expect("a Monitor tab").generation;
        self.app.on_app_event(AppEvent::Db { target: EventTarget::Monitor(id), generation, ev });
    }

    /// A driver event of the query session of tab `index` (its current generation).
    pub fn tab_db(&mut self, index: usize, ev: DbEvent) {
        let t = self.app.tabs.iter().nth(index).expect("tab");
        let (target, generation) = (EventTarget::Tab(t.id), t.exec.generation);
        self.app.on_app_event(AppEvent::Db { target, generation, ev });
    }

    pub fn draw(&mut self, w: u16, h: u16) -> Terminal<TestBackend> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| screens::draw(f, &mut self.app)).unwrap();
        t
    }

    pub fn status(&mut self, w: u16, h: u16) -> String {
        let t = self.draw(w, h);
        row_text(t.backend().buffer(), h - 1)
    }
}

/// Text of a screen row as the terminal shows it (the filler cell after a wide grapheme is
/// skipped).
pub fn row_text(buf: &Buffer, y: u16) -> String {
    let mut s = String::new();
    let mut x = 0;
    while x < buf.area.width {
        let sym = buf[(x, y)].symbol();
        s.push_str(sym);
        x += datarig_tui::text::width(sym).max(1) as u16;
    }
    s
}

/// Whether column `c` of the grid shows whole (from its separator to its last blank), as laid
/// out last.
pub fn whole_on_screen(g: &datarig_tui::widgets::grid::GridState, c: usize) -> bool {
    let end = g.x_off + g.view_w as usize;
    g.col_x.get(c + 1).is_some_and(|&to| g.col_x[c] >= g.x_off && to <= end)
}

/// Three profiles: the test DB, a CJK-named replica and an IPv6 host.
pub fn sample_profiles() -> Vec<datarig_core::profile::ConnectionConfig> {
    use datarig_core::profile::ConnectionConfig;
    // Each profile has its own id (`..Default::default()` makes a new one).
    vec![
        ConnectionConfig { password: String::new(), ..ConnectionConfig::test_db() },
        ConnectionConfig {
            name: "分析-replica".into(),
            host: "analytics.internal".into(),
            port: 6432,
            user: "report".into(),
            database: "warehouse".into(),
            sslmode: "require".into(),
            ..ConnectionConfig::default()
        },
        ConnectionConfig {
            name: "v6".into(),
            host: "::1".into(),
            port: 5432,
            user: "postgres".into(),
            database: "postgres".into(),
            ..ConnectionConfig::default()
        },
    ]
}

/// The sample profiles; `last_used` by name.
pub fn sample_config(last_used: Option<&str>) -> Config {
    let connections = sample_profiles();
    let last_used = last_used.and_then(|n| connections.iter().find(|c| c.name == n)).map(|c| c.id);
    Config { connections, last_used, ..Config::default() }
}

pub fn catalog() -> Catalog {
    let col = |n: &str, t: &str| ColumnInfo::new(n, t);
    let rel = |s: &str, n: &str, v: bool, cols: Vec<ColumnInfo>| Relation {
        schema: s.into(),
        name: n.into(),
        is_view: v,
        columns: cols,
    };
    Catalog {
        schemas: vec!["analytics".into(), "public".into(), "shop".into()],
        relations: vec![
            rel("analytics", "events", false, vec![col("id", "bigint"), col("event_type", "text")]),
            rel("shop", "orders", false, vec![col("id", "bigint"), col("user_id", "bigint"), col("status", "text")]),
            rel(
                "shop",
                "users",
                false,
                vec![
                    col("id", "bigint"),
                    col("email", "text"),
                    col("name", "text"),
                    col("nickname", "text"),
                    col("profile", "jsonb"),
                ],
            ),
        ],
    }
}

/// [`catalog`] with `shop.orders.status` of an enumerated type (`order_status`: pending, paid,
/// shipped, cancelled), as the PostgreSQL driver reads an enum.
pub fn values_catalog() -> Catalog {
    let mut cat = catalog();
    let orders = cat.relations.iter_mut().find(|r| r.name == "orders").expect("shop.orders");
    let status = orders.columns.iter_mut().find(|c| c.name == "status").expect("its status");
    status.type_name = "order_status".into();
    let values: Vec<String> = ["pending", "paid", "shipped", "cancelled"].map(String::from).into();
    status.values = Some(values.into());
    cat
}

pub fn meta(name: &str, ty: &str, numeric: bool, json: bool) -> ColumnMeta {
    // The kind the PostgreSQL driver gives a column of that type.
    let kind = match ty {
        "int4" | "int8" => ValueKind::Integer,
        "numeric" => ValueKind::Decimal,
        "json" | "jsonb" => ValueKind::Json,
        "date" => ValueKind::Date,
        "text" => ValueKind::Text,
        _ => ValueKind::Other,
    };
    ColumnMeta {
        name: name.into(),
        type_name: ty.into(),
        numeric,
        json,
        kind,
        origin: None,
        styled: false,
        zoned: false,
        dated: Default::default(),
        ascii_whole_only: false,
        undecodable: false,
        may_be_cut: false,
    }
}

/// A result column that comes from column `column` of table `table` (see [`shop_keys`]).
pub fn meta_from(name: &str, ty: &str, numeric: bool, table: u32, column: i16) -> ColumnMeta {
    ColumnMeta { origin: Some(ColumnOrigin::Pg { table, column }), ..meta(name, ty, numeric, false) }
}

/// Ids of the tables of [`shop_keys`].
pub const USERS: u32 = 16_401;
pub const ORDERS: u32 = 16_402;
pub const ORDER_ITEMS: u32 = 16_403;

/// The keys of the test database's `shop` tables as the driver reports them: users (id PK,
/// email UQ), orders (id PK, user_id FK), order_items (order_id + line_no composite PK,
/// order_id and product_id FK).
pub fn shop_keys() -> KeyCatalog {
    use datarig_core::driver::keys::KeyKind;
    let cols =
        |names: &[&str]| names.iter().enumerate().map(|(i, n)| (i as i16 + 1, n.to_string())).collect::<Vec<_>>();
    let mut k = KeyCatalog::default();
    k.add_table(USERS, "shop", "users", cols(&["id", "email", "name", "nickname", "profile"]));
    k.add_table(ORDERS, "shop", "orders", cols(&["id", "user_id", "status", "total_amount"]));
    k.add_table(ORDER_ITEMS, "shop", "order_items", cols(&["order_id", "line_no", "product_id", "quantity"]));
    k.mark(USERS, &[1], KeyKind::Primary);
    k.mark(USERS, &[2], KeyKind::Unique);
    k.mark(ORDERS, &[1], KeyKind::Primary);
    k.mark(ORDERS, &[2], KeyKind::Foreign);
    k.mark(ORDER_ITEMS, &[1, 2], KeyKind::Primary);
    k.mark(ORDER_ITEMS, &[1], KeyKind::Foreign);
    k.mark(ORDER_ITEMS, &[3], KeyKind::Foreign);
    k
}

/// The key-only read of the active table tab's table answered, on profile `profile`'s own
/// metadata session: primary key `pk` (none: no key). Panics when the tab asked for none.
pub fn keys_came(h: &mut Harness, profile: &str, pk: &[&str]) {
    use datarig_core::driver::keys::OrderKeys;
    let keys = OrderKeys { primary_key: pk.iter().map(|c| c.to_string()).collect(), ..OrderKeys::default() };
    keys_came_with(h, profile, keys);
}

/// The key-only read of the active table tab's table answered with `keys`, on profile
/// `profile`'s own metadata session. Panics when the tab asked for none.
pub fn keys_came_with(h: &mut Harness, profile: &str, keys: datarig_core::driver::keys::OrderKeys) {
    use datarig_tui::app::table_query::OrderKeysState;
    let request = match h.app.tab().doc.table_query.as_ref().map(|q| &q.order_keys) {
        Some(OrderKeysState::Asked { request, .. }) => *request,
        other => panic!("no keys asked for: {other:?}"),
    };
    h.meta_db(profile, DbEvent::TableKeys { id: request, result: Ok(keys) });
}

/// The structure of `shop.users` as the driver reports it: about 11,000 rows in 4.2 MB, an
/// identity-free serial key, a unique email, indexes (one partial), no checks, two triggers (one
/// disabled), no foreign keys.
pub fn users_structure() -> TableStructure {
    use datarig_core::driver::structure::*;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let col = |name: &str, ty: &str, not_null: bool, default: Option<&str>| StructureColumn {
        name: name.into(),
        type_name: ty.into(),
        not_null,
        default: default.map(str::to_string),
        fill: ColumnFill::Default,
        enum_labels: Vec::new(),
        collation: None,
        invisible: false,
        base_type: None,
    };
    let index =
        |name: &str, cols: &[&str], unique: bool, predicate: Option<&str>, primary: bool, constraint: bool| Index {
            name: name.into(),
            columns: s(cols),
            options: Vec::new(),
            include: Vec::new(),
            key_columns: cols.iter().map(|c| Some(c.to_string())).collect(),
            include_columns: Vec::new(),
            unique,
            method: "btree".into(),
            predicate: predicate.map(str::to_string),
            primary,
            constraint,
            definition: String::new(),
            valid: true,
        };
    let mut t = TableStructure::new(RelationKind::Table);
    t.estimated_rows = Some(11_000);
    t.total_bytes = Some(4_404_019);
    t.columns = vec![
        col("id", "bigint", true, Some("nextval('shop.users_id_seq'::regclass)")),
        col("email", "text", true, None),
        col("name", "text", true, None),
        col("nickname", "text", false, None),
        col("profile", "jsonb", false, Some("'{}'::jsonb")),
    ];
    t.primary_key = Some(KeyConstraint { name: "users_pkey".into(), columns: s(&["id"]), definition: String::new() });
    t.unique_constraints =
        vec![KeyConstraint { name: "users_email_key".into(), columns: s(&["email"]), definition: String::new() }];
    t.indexes = vec![
        index("users_email_key", &["email"], true, None, false, true),
        index("users_nickname_idx", &["nickname"], false, Some("nickname IS NOT NULL"), false, false),
        index("users_pkey", &["id"], true, None, true, true),
    ];
    t.indexes[1].options = s(&["DESC"]);
    t.triggers = vec![
        Trigger {
            name: "users_audit".into(),
            timing: TriggerTiming::After,
            events: vec![TriggerEvent::Insert, TriggerEvent::Delete],
            for_each_row: false,
            function: "shop.audit".into(),
            enabled: false,
            update_columns: Vec::new(),
            condition: None,
            definition: String::new(),
        },
        Trigger {
            name: "users_touch".into(),
            timing: TriggerTiming::Before,
            events: vec![TriggerEvent::Update],
            for_each_row: true,
            function: "shop.touch".into(),
            enabled: true,
            update_columns: s(&["name"]),
            condition: Some("old.name IS DISTINCT FROM new.name".into()),
            definition: String::new(),
        },
    ];
    t
}

/// The structure of `shop.orders`: never analyzed (no row estimate), a foreign key to
/// `shop.users` and one to `analytics.events` (`ON DELETE CASCADE ON UPDATE SET NULL`), a check.
pub fn orders_structure() -> TableStructure {
    use datarig_core::driver::structure::*;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let col = |name: &str, ty: &str| StructureColumn {
        name: name.into(),
        type_name: ty.into(),
        not_null: true,
        default: None,
        fill: ColumnFill::Default,
        enum_labels: Vec::new(),
        collation: None,
        invisible: false,
        base_type: None,
    };
    let mut t = TableStructure::new(RelationKind::Table);
    t.total_bytes = Some(8192);
    t.columns = vec![col("id", "bigint"), col("user_id", "bigint"), col("status", "text")];
    t.columns[0].fill = ColumnFill::IdentityAlways;
    t.primary_key = Some(KeyConstraint { name: "orders_pkey".into(), columns: s(&["id"]), definition: String::new() });
    let fk = |name: &str, cols: &[&str], schema: &str, table: &str, on_delete, on_update| ForeignKey {
        name: name.into(),
        columns: s(cols),
        ref_schema: schema.into(),
        ref_table: table.into(),
        ref_columns: s(&["id"]),
        on_delete,
        on_update,
        definition: String::new(),
    };
    t.foreign_keys = vec![
        fk("orders_event_fkey", &["id"], "analytics", "events", FkAction::Cascade, FkAction::SetNull),
        fk("orders_user_id_fkey", &["user_id"], "shop", "users", FkAction::NoAction, FkAction::NoAction),
    ];
    t.checks = vec![CheckConstraint {
        name: "orders_status_check".into(),
        expression: "status = ANY (ARRAY['pending'::text, 'paid'::text])".into(),
        columns: s(&["status"]),
        definition: String::new(),
    }];
    t
}

/// The eight hand-crafted edge-case users from `dev/init/02_seed.sql`.
pub fn edge_rows() -> (Vec<ColumnMeta>, Vec<Vec<Option<String>>>) {
    let cols = vec![
        meta("id", "int8", true, false),
        meta("name", "text", false, false),
        meta("nickname", "text", false, false),
        meta("address", "text", false, false),
        meta("profile", "jsonb", false, true),
    ];
    let r = |id: &str, name: &str, nick: Option<&str>, addr: Option<&str>, prof: &str| {
        vec![Some(id.into()), Some(name.into()), nick.map(Into::into), addr.map(Into::into), Some(prof.into())]
    };
    let rows = vec![
        r(
            "1",
            "陳大文",
            Some("大文🐘"),
            Some("臺北市信義區信義路五段7號, 台北101大樓 10樓"),
            r#"{"lang": "ko", "tags": ["dev", "db"]}"#,
        ),
        r("2", "林美玲", None, Some("高雄市前鎮區成功二路 55號"), "{}"),
        r("3", "張志明", Some("👨‍👩‍👧‍👦 family"), None, r#"{"vip": true, "level": 7}"#),
        r("4", "Emoji テスト", Some("🔥🚀✨🎉"), Some("沖縄県那覇市おもろまち 242 🏝️"), r#"{"flags": ["🇰🇷", "🇺🇸"]}"#),
        r("5", "山田太郎", Some("やまだ"), Some("東京都渋谷区道玄坂1-2-3"), r#"{"lang": "ja"}"#),
        r("6", "王小明", None, Some("北京市海淀区中关村大街1号"), r#"{"lang": "zh"}"#),
        r(
            "7",
            "Plain ASCII User",
            Some("ascii_only"),
            Some("1600 Amphitheatre Pkwy, Mountain View, CA"),
            r#"{"lang": "en"}"#,
        ),
        r(
            "8",
            "全角 ＡＢＣ 半角 ｱｲｳ",
            Some("e\u{301} combining"),
            Some("タブ\t入り住所 (tab inside)"),
            r#"{"multiline": true}"#,
        ),
    ];
    (cols, rows)
}

/// Run the statement under the cursor via Ctrl+E and answer with the edge-case rows.
pub fn with_edge_results(lang: Lang) -> Harness {
    let mut h = Harness::connected(lang);
    h.ctrl('e');
    let sent = h.sent();
    assert!(
        matches!(&sent[..], [DbCommand::Execute { max_rows: None, id: 1, statements, paging: PagingMode::NoHold, tx: TxRule::Auto }] if statements == &["SELECT * FROM shop.users WHERE id <= 8"]),
        "{sent:?}"
    );
    let (cols, rows) = edge_rows();
    h.db(DbEvent::Page { id: 1, columns: Some(cols), rows, more: false, elapsed: Duration::from_millis(12) });
    h
}

// ── A file system for the pickers' folder reads ────────────────────────────────────────

/// What a faked folder answers: its entries, or an error of this kind.
pub type Listing = Result<Vec<(String, Kind)>, std::io::ErrorKind>;

/// The real file system, except that the folders in `hang` do not answer until the gate opens
/// (a test that forgets to open it fails after a while instead of hanging), those in `fake`
/// answer what is put there (one faked with its entries is a folder, on disk or not), and a list
/// of one in `broken` fails inside. `lists` counts the lists of each folder. A new file at a path
/// in `refuse` is refused with that error, never made.
#[derive(Default)]
pub struct FakeFs {
    pub hang: Mutex<Vec<PathBuf>>,
    gate: (Mutex<bool>, std::sync::Condvar),
    pub fake: Mutex<HashMap<PathBuf, Listing>>,
    pub broken: Mutex<Vec<PathBuf>>,
    pub lists: Mutex<HashMap<PathBuf, usize>>,
    pub refuse: Mutex<HashMap<PathBuf, std::io::ErrorKind>>,
}

impl FakeFs {
    fn wait(&self, p: &Path) {
        if !self.hang.lock().unwrap().iter().any(|h| h == p) {
            return;
        }
        let (open, cv) = &self.gate;
        let g = open.lock().unwrap();
        let (g, _) = cv.wait_timeout_while(g, Duration::from_secs(60), |open| !*open).unwrap();
        assert!(*g, "the gate of {} was never opened", p.display());
    }

    /// The hanging folders answer from now on.
    pub fn release(&self) {
        let (open, cv) = &self.gate;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }

    /// How many times folder `dir` was listed.
    pub fn lists_of(&self, dir: &Path) -> usize {
        self.lists.lock().unwrap().get(dir).copied().unwrap_or(0)
    }
}

impl FileSystem for FakeFs {
    fn list(&self, dir: &Path) -> std::io::Result<Vec<(String, Kind)>> {
        *self.lists.lock().unwrap().entry(dir.to_path_buf()).or_default() += 1;
        self.wait(dir);
        assert!(!self.broken.lock().unwrap().iter().any(|b| b == dir), "a list that fails inside");
        match self.fake.lock().unwrap().get(dir) {
            Some(Ok(v)) => Ok(v.clone()),
            Some(Err(k)) => Err(std::io::Error::from(*k)),
            None => RealFileSystem.list(dir),
        }
    }
    fn readable(&self, dir: &Path) -> std::io::Result<()> {
        self.wait(dir);
        match self.fake.lock().unwrap().get(dir) {
            Some(Err(k)) => Err(std::io::Error::from(*k)),
            _ => RealFileSystem.readable(dir),
        }
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.wait(path);
        if matches!(self.fake.lock().unwrap().get(path), Some(Ok(_))) {
            return true;
        }
        RealFileSystem.is_dir(path)
    }
    fn is_link(&self, path: &Path) -> bool {
        RealFileSystem.is_link(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        self.wait(path);
        RealFileSystem.create_dir(path)
    }
    fn file_meta(&self, path: &Path) -> std::io::Result<datarig_tui::app::folder_read::FileMeta> {
        self.wait(path);
        RealFileSystem.file_meta(path)
    }
    fn create_file(&self, path: &Path) -> std::io::Result<()> {
        self.wait(path);
        let refused = self.refuse.lock().unwrap().get(path).copied();
        match refused {
            Some(k) => Err(std::io::Error::from(k)),
            None => RealFileSystem.create_file(path),
        }
    }
}

/// The plan format a MariaDB server gives.
pub const MARIADB_PLAN: datarig_core::driver::ExplainFormat = datarig_core::driver::ExplainFormat::MariaDbJson;

/// The edits a MariaDB server takes.
pub const MARIADB_EDITS: datarig_core::driver::EditFormat = datarig_core::driver::EditFormat::MariaDb;

/// The edits a MySQL server of 8.0.17 or later takes.
pub const MYSQL_EDITS: datarig_core::driver::EditFormat =
    datarig_core::driver::EditFormat::MySql(datarig_core::driver::MySqlEdit { nowait: true });

/// What a MySQL-family session says its server is (`DbEvent::Server`), for a server whose plan
/// format and edits, as the app reads them from its facts (`engine::said_words`), are `explain`
/// and `edit`: MariaDB 11.4.5 with `maria` (MariaDB's plan and edits), else MySQL 8.4.6 for both, 8.0.16
/// for the plan alone and 8.0.15 for neither. Fails unless the facts say those words.
pub fn mysql_facts_saying(
    maria: bool,
    explain: Option<datarig_core::driver::ExplainFormat>,
    edit: Option<datarig_core::driver::EditFormat>,
) -> DbEvent {
    use datarig_core::engine::{EngineFacts, EngineId, Fact, MyFacts, ServerFacts, Topology, Version, Why};
    let (engine, (major, minor, patch)) = match (maria, explain.is_some(), edit.is_some()) {
        (true, ..) => (EngineId::MariaDb, (11, 4, 5)),
        (false, true, true) => (EngineId::MySql, (8, 4, 6)),
        (false, true, false) => (EngineId::MySql, (8, 0, 16)),
        (false, false, _) => (EngineId::MySql, (8, 0, 15)),
    };
    let handshake = Version::new(major, minor, patch);
    let my = MyFacts::new(handshake, engine);
    let detail = match maria {
        true => EngineFacts::MariaDb(my),
        false => EngineFacts::MySql(my),
    };
    let facts = ServerFacts {
        version: Fact::Known(handshake),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail,
    };
    assert_eq!(datarig_core::engine::said_words(&facts), Some((explain, edit)), "the words its facts say");
    DbEvent::Server(std::sync::Arc::new(facts))
}

/// What a MySQL-family session says first: what its server is, MariaDB with `maria` (its
/// language MariaDB's) else MySQL, at `version` (`None`: a version line that did not parse).
pub fn server_said(maria: bool, version: Option<(u16, u16, u16)>) -> Vec<DbEvent> {
    use datarig_core::engine::{EngineFacts, EngineId, Fact, MyFacts, ServerFacts, Topology, Version, Why};
    let (major, minor, patch) = version.unwrap_or((8, 0, 36));
    let handshake = Version::new(major, minor, patch);
    let (detail, language) = match maria {
        true => (
            EngineFacts::MariaDb(MyFacts::new(handshake, EngineId::MariaDb)),
            Some(Dialect::MariaDb(datarig_core::sql::dialect::MySqlMode::default())),
        ),
        false => (EngineFacts::MySql(MyFacts::new(handshake, EngineId::MySql)), None),
    };
    let facts = ServerFacts {
        version: version.map_or(Fact::Unknown(Why::VersionUnknown), |_| Fact::Known(handshake)),
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail,
    };
    let mut said: Vec<DbEvent> = language.map(|d| DbEvent::Language(Language::Sql(d))).into_iter().collect();
    said.push(DbEvent::Server(std::sync::Arc::new(facts)));
    said
}

/// Tab `index`'s lost session opened again by a run (`sql`), the new session saying `said` and
/// that it connected before the run fails, so the tab's result stays the one read before. Fails
/// unless the tab now has a session of another generation that said what its server is.
pub fn reconnect_keeping_the_result(h: &mut Harness, index: usize, sql: &str, said: Vec<DbEvent>) {
    let generation = h.app.tabs.iter().nth(index).expect("tab").exec.generation;
    h.app.run(vec![sql.to_string()]);
    let run = h
        .sent()
        .into_iter()
        .rev()
        .find_map(|c| match c {
            DbCommand::Execute { id, .. } => Some(id),
            _ => None,
        })
        .expect("a run sent");
    for ev in said {
        h.tab_db(index, ev);
    }
    h.tab_db(index, DbEvent::Connected);
    let error = datarig_core::driver::DbError::Server("ERROR 1146 (42S02): no such table".into());
    h.tab_db(index, DbEvent::Failed { id: run, error, cancelled: false });
    let t = h.app.tabs.iter().nth(index).expect("tab");
    assert_ne!(t.exec.generation, generation, "a new session");
    assert!(t.exec.current_facts().is_some(), "the new session said what its server is");
}

/// What a test's launch hands back: the app, its harness, or the harness with more.
pub trait Launched {
    fn launched_app(&self) -> &App;
}

impl Launched for App {
    fn launched_app(&self) -> &App {
        self
    }
}

impl Launched for Harness {
    fn launched_app(&self) -> &App {
        &self.app
    }
}

impl<T> Launched for (Harness, T) {
    fn launched_app(&self) -> &App {
        &self.0.app
    }
}

/// Launch again on the state directory `state` that an earlier launch of the same test has
/// let go of (dropped), and own its workspace.
///
/// The instance lock is an OS file lock (`flock` on unix) on `<state>/lock`, held by the open
/// file, not by the process. When another test of this binary starts a process on its own
/// thread while the earlier launch is still open, the child gets a copy of every open file,
/// the lock's included, from the fork until it runs its program (the lock file is opened
/// close-on-exec, so not after). A relaunch in that moment finds the lock taken and starts
/// read-only, as a second instance would (not the read-only of a `workspace.toml` of a later
/// version, which it restored). Such a launch is dropped and done again, every 10 ms for 5 s at
/// most; then the launch must own the workspace.
///
/// A launch does some work before it takes the lock (the saved queries' index is repaired, the
/// usage file is written the first time, spill files of crashed runs are swept): a test whose
/// fixture that work changes uses [`relaunch_with`].
pub fn relaunch<T: Launched>(state: &Path, launch: impl FnMut() -> T) -> T {
    relaunch_with(state, || {}, launch)
}

/// [`relaunch`], with `prepare` run before every attempt, so that each one starts from the
/// fixture the test set up and not from what a dropped attempt changed before the lock.
pub fn relaunch_with<T: Launched>(state: &Path, mut prepare: impl FnMut(), mut launch: impl FnMut() -> T) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        prepare();
        let launched = launch();
        let app = launched.launched_app();
        if !app.read_only || app.workspace_newer.is_some() {
            return launched;
        }
        assert!(Instant::now() < deadline, "the relaunch never owned the workspace at {}", state.display());
        drop(launched);
        std::thread::sleep(Duration::from_millis(10));
    }
}
