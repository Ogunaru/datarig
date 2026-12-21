//! Connection state per profile: each profile has its own metadata session, schema
//! tree and completion catalog. Tabs borrow a profile's connection; each opens its own query
//! session. Events and password commands carry the generation of the attempt that started
//! them, so what an older attempt of the same profile sends is dropped.

use super::{Notice, TabId};
use crate::widgets::tree::Tree;
use datarig_core::driver::{KeyCatalog, KeyMarks, Session};
use datarig_core::profile::{ConnectionConfig, ProfileId};
use datarig_core::sql::complete::Catalog;
use datarig_core::sql::values::CheckValues;
use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, OnceLock};
use std::time::Instant;

/// What completion knows of a table's checks (the values they allow its columns), by
/// `(schema, table)`. Read from the table's structure, which the explorer or completion asks
/// for; forgotten when the catalog is read again or DDL ran. A table not in the map, or whose
/// structure could not be read, is not known.
pub type ChecksCache = HashMap<(String, String), TableChecks>;

/// After a structure could not be read (another session holds a lock on the table, say),
/// completion asks for it again only this much later.
pub const CHECKS_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

/// The waits before key columns that another session's lock kept from being read are read
/// again by themselves, one after another; then no more (a lock still there stays said).
pub const KEYS_RETRY: [std::time::Duration; 3] =
    [std::time::Duration::from_secs(2), std::time::Duration::from_secs(10), std::time::Duration::from_secs(30)];

/// Key columns that another session's lock kept from being read: read again later
/// ([`KEYS_RETRY`]), or at once when a copy or an export needs them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeysRetry {
    /// How many of [`KEYS_RETRY`]'s reads were sent.
    pub tries: usize,
    /// When the next of them goes; `None` while a read is on its way or none is left.
    pub due: Option<Instant>,
    /// A read is on its way.
    pub reading: bool,
    /// It was one of [`KEYS_RETRY`]'s (its failure is not said again).
    pub by_timer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableChecks {
    /// Its structure was asked for and has not come.
    Asked,
    Known(Vec<CheckValues>),
    /// Its structure could not be read at this time: not known, asked again after
    /// [`CHECKS_RETRY`].
    Failed(Instant),
}

/// A connection attempt in progress (a spinner; `Esc` cancels it).
#[derive(Clone, Debug)]
pub struct Connecting {
    pub name: String,
    pub started: Instant,
    /// A password was sent (otherwise an auth failure means "no saved password").
    pub had_password: bool,
    /// Its password is being read from the keychain (nothing was sent to the server yet):
    /// `Ctrl+C` in a tab of the profile cancels the attempt too.
    pub keychain: bool,
    /// Its SSH tunnel is opening, at this stage.
    pub tunnel: Option<datarig_ssh::tunnel::Stage>,
}

/// A statement run in a tab whose profile was not connected yet: it runs once that profile
/// connects, and only if tab `tab` still exists, is still bound to `profile` and still has
/// the tab generation `binding` it had when it was queued. Anything else drops it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued {
    pub tab: TabId,
    pub profile: ProfileId,
    pub binding: u64,
    pub statements: Vec<String>,
    /// What the user saw and said yes to before it was queued (nothing: not asked): judged
    /// again when it is sent, anything more that asks is asked again.
    pub confirmed: Vec<super::safety::Dangerous>,
    /// The language the statements were read in.
    pub read_in: datarig_core::sql::dialect::Language,
}

/// How the last read of a connection's keys went, beside what it read ([`Keys`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeysRead {
    /// The local time of day of the last read that answered (`14:03`).
    pub at: Option<String>,
    /// The last read gave up on a lock another session held: asking again may work.
    pub locked: bool,
}

/// The key constraints of a profile's tables. Not knowing them is never taken for "no keys":
/// the grid then shows no marks, the inspector says they are not known and a copy as SQL
/// INSERT does not name a table.
#[derive(Clone, Debug, Default)]
pub enum Keys {
    /// Not read yet (or being read again after a refresh), or the driver cannot tell.
    #[default]
    Unknown,
    /// The catalog, and the relations graph of its links once something asks for it: a read
    /// is a new value, so the graph is built once per read ([`Keys::graph`]).
    Loaded(Stamped<KeyCatalog>, RelationsGraph),
    /// Reading them failed: why.
    Failed(String),
}

/// The relations graph of a read catalog, built the first time it is asked for.
#[derive(Clone, Debug, Default)]
pub struct RelationsGraph(OnceLock<Option<Box<datarig_core::relations::Graph>>>);

/// A value read from the server and the number of its read. Every value put here is a new
/// read with a number of its own (a copy keeps it), and the value cannot be changed in place:
/// what was worked out from one read (a laid out view) is never taken for another's.
#[derive(Clone, Debug)]
pub struct Stamped<T> {
    value: T,
    read: u64,
}

impl<T> Stamped<T> {
    pub fn new(value: T) -> Self {
        static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self { value, read: READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 }
    }

    /// The number of the read (never 0).
    pub fn read(&self) -> u64 {
        self.read
    }
}

impl<T: Default> Default for Stamped<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> std::ops::Deref for Stamped<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl Keys {
    /// Catalog `k` as read, its graph not built yet.
    pub fn loaded(k: KeyCatalog) -> Self {
        Keys::Loaded(Stamped::new(k), RelationsGraph::default())
    }

    /// The catalog, when it was read.
    pub fn catalog(&self) -> Option<&KeyCatalog> {
        match self {
            Keys::Loaded(k, _) => Some(k),
            _ => None,
        }
    }

    /// The relations graph of the catalog, when it was read with its links: built on the first
    /// call after a read, the same one after that.
    pub fn graph(&self) -> Option<&datarig_core::relations::Graph> {
        let Keys::Loaded(k, g) = self else { return None };
        g.0.get_or_init(|| super::relations::build_graph(k).map(Box::new)).as_deref()
    }

    /// The number of the read, when the keys were read: another read has another.
    pub fn read_id(&self) -> Option<u64> {
        match self {
            Keys::Loaded(k, _) => Some(k.read()),
            _ => None,
        }
    }

    /// The marks of the column `origin` names (none while the keys are not known).
    pub fn marks(&self, origin: Option<&datarig_core::driver::ColumnOrigin>) -> KeyMarks {
        self.catalog().map(|k| k.marks(origin)).unwrap_or_default()
    }
}

/// Where a profile's connection is (the explorer's node state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeState {
    Disconnected,
    Connecting,
    Connected,
    Failed,
}

/// Whose answer of a type's kind it is ([`ProfileConn::type_kinds`]): the database, the
/// connection's generation, the tab and its query session's generation, the type's oid.
pub type TypeKindKey = (String, u64, super::tabs::TabId, u64, u32);

/// What the metadata session said of the extensions the profile's environment allows on
/// read-only ([`ProfileConn::extension_functions`]): of the extensions `extensions` as asked.
#[derive(Clone, Debug)]
pub struct ExtensionRead {
    pub extensions: Vec<String>,
    pub state: ExtensionState,
}

/// Where the read of [`ExtensionRead`] is.
#[derive(Clone, Debug)]
pub enum ExtensionState {
    /// Asked (`DbCommand::LoadExtensionFunctions`), the answer has not come.
    Pending,
    /// The read failed: asked again on an explorer refresh or a reconnect.
    Failed,
    /// The catalog's answer, of the database `database` the metadata session said it read it
    /// in (never the profile's settings, which may have changed since it connected).
    Read { database: String, functions: datarig_core::sql::risk::ExtensionFunctions },
}

/// The connection of one profile.
pub struct ProfileConn {
    /// Whether the app said that the profile's server is another engine of its family than the
    /// one the profile names (once per profile while the app runs: kept across attempts).
    pub sibling_noticed: bool,
    /// That notice while the attempt has not connected yet: shown again after the connection's
    /// own status, which would replace it.
    pub sibling_notice: Option<Notice>,
    /// Whether the app said that a connection pooler refused the startup options of the
    /// profile's sessions (once per profile while the app runs: kept across attempts).
    pub options_refused_noticed: bool,
    /// The profile's metadata session (tree, catalog).
    pub meta: Option<Session>,
    /// Generation of the current attempt: events and password commands of older attempts of
    /// this profile are dropped.
    pub generation: u64,
    /// The metadata session reported `Connected`.
    pub connected: bool,
    /// Connection attempt in progress.
    pub connecting: Option<Connecting>,
    /// Why the last attempt failed or the connection was lost (the explorer's error line).
    pub error: Option<Notice>,
    /// The current attempt's password was typed in the password prompt.
    pub prompted: bool,
    pub tree: Tree,
    pub catalog: Stamped<Catalog>,
    /// Why the catalog could not be read (the last one read, if any, stays).
    pub catalog_error: Option<String>,
    /// The checks' values completion knows, of the profile's own database.
    pub checks: ChecksCache,
    /// The key constraints of the profile's tables, read once per
    /// connection and again on a schema refresh.
    pub keys: Keys,
    /// When they were last read, and whether the last read met a lock.
    pub keys_read: KeysRead,
    /// Set while the keys failed because another session held a lock ([`KeysRetry`]).
    pub keys_retry: Option<KeysRetry>,
    /// The profile with the password of the current attempt: tabs open their query sessions
    /// with it, without asking the password source again.
    pub resolved: Option<ConnectionConfig>,
    /// Statements that wait for the connection, at most one per tab (run once it is
    /// connected, see [`Queued`]).
    pub pending: Vec<Queued>,
    /// The profile's node shows its schema tree (while connected).
    pub expanded: bool,
    /// Expand the node once the current attempt connects (Enter / `l` in the explorer).
    pub expand_on_connect: bool,
    /// Open a console tab once the current attempt connects, if the profile has no tab yet; `true`: and focus its editor (quick connect).
    pub console: Option<bool>,
    /// The database the metadata session works in, as the server said.
    pub database: Option<String>,
    /// The kinds (`pg_type.typtype`) of types of the profile's own database the metadata
    /// session was asked (`DbCommand::LoadTypeKinds`), by the database, the attempt (the
    /// `generation` of the connection that answered: another connection may reach another
    /// server, where the same oid is another type), the tab that asked with its query session's
    /// generation (an answer counts only for results of that session) and the type's oid:
    /// `None` while the answer has not come; `?` for a type the answer did not list (dropped).
    pub type_kinds: std::collections::HashMap<TypeKindKey, Option<char>>,
    /// The current attempt's read of the functions of the extensions the profile's environment
    /// allows on read-only, in the metadata session's database; `None` until asked.
    pub extension_functions: Option<ExtensionRead>,
    /// The server's databases (`DbCommand::LoadDatabases`), once asked: the names, or why they
    /// could not be read.
    pub databases: Option<Result<Vec<String>, String>>,
    /// The explorer asked for [`ProfileConn::databases`] and the answer has not come (step
    /// 2.7.2: they are asked for once when the profile's node opens).
    pub databases_asked: bool,
    /// The explorer's node of the profile's own database is open (its schema tree shows).
    pub own_open: bool,
    /// The explorer's nodes of other databases that are open (their aux session's tree shows).
    pub open_dbs: BTreeSet<String>,
    /// A session of the current attempt turned its statement cache off and the status bar said
    /// so: the other sessions of the profile say it in their Messages only.
    pub cache_off_said: bool,
    /// The profile's open SSH tunnel.
    pub tunnel: Option<super::tunnel::ProfileTunnel>,
    /// The profile with its database password, waiting for the tunnel to open.
    pub tunnel_wait: Option<ConnectionConfig>,
    /// Why its tunnel ended, while the profile is not connected again.
    pub tunnel_lost: Option<Notice>,
    /// The language the profile's last query session said its text is read in
    /// (`DbEvent::Language`: a MySQL server's sql mode): what a tab of the profile reads its text
    /// in until its own session says. Kept while the profile is not connected.
    pub language: Option<datarig_core::sql::dialect::Language>,
    /// A session of the current attempt (the metadata session or a tab's) said its server's
    /// reports name two engines: from then on, until another attempt starts, every statement
    /// of the profile is judged on both engines' rules, whatever a session says later.
    pub two_engines: bool,
    /// What the current attempt's metadata session found its server to be (`DbEvent::Server`);
    /// `None` until it says, and from when that session is lost or closed or another attempt
    /// starts.
    pub facts: Option<std::sync::Arc<datarig_core::engine::ServerFacts>>,
    /// The plan format the current attempt's server gives, as the last session of it said, for a
    /// tab whose own session has not (`App::own_words`)
    /// (`engine::said_words` of its `DbEvent::Server`); `None` until one says, or on an engine
    /// whose sessions say none, when the format asked of the engine a tab's text is read in
    /// holds (`App::tab_explain`).
    pub explain: Option<Option<datarig_core::driver::ExplainFormat>>,
    /// The edits the current attempt's server takes, as the last session of it said, for a tab
    /// whose own session has not (`App::own_words`)
    /// (`engine::said_words` of its `DbEvent::Server`); `None` until one says, or on an engine
    /// whose sessions say none, when the driver's (`Capabilities::edit`) holds.
    pub edit: Option<Option<datarig_core::driver::EditFormat>>,
    /// How the current attempt's metadata session's traffic goes (`DbEvent::Encryption`, sent
    /// right before `Connected`); `None` until it says.
    pub encryption: Option<datarig_core::tls::Encryption>,
    /// The current metadata session opened although the server did not keep it read-only
    /// (`DbEvent::ReadOnlyUnconfirmed`): what the server reported and answered, for the session
    /// view. Cleared when that session ends or another attempt starts.
    pub read_only_unconfirmed: Option<String>,
    /// When a session of the profile was last used (a run, an explorer read, an answer of any
    /// of its sessions), by the app's clock and the wall clock: idle since
    /// ([`super::idle`]).
    pub used: Option<(Instant, std::time::SystemTime)>,
    /// The profile's sessions were closed for being idle (why, for the explorer): the next
    /// action connects again with the password the profile connected with.
    pub idle_closed: Option<Notice>,
}

impl ProfileConn {
    fn new() -> Self {
        Self {
            sibling_noticed: false,
            sibling_notice: None,
            options_refused_noticed: false,
            meta: None,
            generation: 0,
            connected: false,
            connecting: None,
            error: None,
            prompted: false,
            tree: Tree::new(),
            catalog: Stamped::default(),
            catalog_error: None,
            checks: ChecksCache::new(),
            keys: Keys::Unknown,
            keys_read: KeysRead::default(),
            keys_retry: None,
            resolved: None,
            pending: Vec::new(),
            expanded: false,
            expand_on_connect: false,
            console: None,
            database: None,
            type_kinds: Default::default(),
            extension_functions: None,
            databases: None,
            databases_asked: false,
            own_open: true,
            open_dbs: BTreeSet::new(),
            cache_off_said: false,
            tunnel: None,
            tunnel_wait: None,
            tunnel_lost: None,
            language: None,
            two_engines: false,
            facts: None,
            explain: None,
            edit: None,
            encryption: None,
            read_only_unconfirmed: None,
            used: None,
            idle_closed: None,
        }
    }

    /// Back to "not connected": the session state, the tree, what the server was found to be
    /// and what waited for the attempt are dropped (the sessions must be closed already); only
    /// the language its sessions last said is kept.
    pub fn reset(&mut self) {
        let (generation, language) = (self.generation, self.language);
        *self = Self::new();
        (self.generation, self.language) = (generation, language);
    }

    pub fn state(&self) -> NodeState {
        if self.connecting.is_some() {
            NodeState::Connecting
        } else if self.connected {
            NodeState::Connected
        } else if self.error.is_some() {
            NodeState::Failed
        } else {
            NodeState::Disconnected
        }
    }
}

static EMPTY_CATALOG: LazyLock<Catalog> = LazyLock::new(Catalog::default);
static UNKNOWN_KEYS: LazyLock<Keys> = LazyLock::new(|| Keys::Unknown);

/// How long an aux metadata session stays open when no tab works in its database and nothing
/// used it. Fixed; the policy's `paging_idle_timeout` is about portals.
pub const AUX_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// A metadata session of a profile in another database than the profile's own (a
/// database is a connection of its own in PostgreSQL): that database's schemas for the picker
/// and the explorer, its completion catalog and its keys for the tabs that work there. Opened on
/// demand once the profile is connected, closed with the profile's sessions, and closed after
/// [`AUX_IDLE`] when no tab works there and nothing used it; what it read stays,
/// and the next use opens it again (as it does after a failure or a lost connection).
pub struct AuxMeta {
    /// Its id: events carry it (`EventTarget::Aux`); an id no aux has any more is stale. A
    /// session opened again gets a new one.
    pub id: u64,
    pub profile: ProfileId,
    pub database: String,
    pub session: Option<Session>,
    /// The database's schemas, once read, or why they could not be (unknown until then).
    pub schemas: Option<Result<Vec<String>, String>>,
    pub catalog: Stamped<Catalog>,
    /// The checks' values completion knows, of this database.
    pub checks: ChecksCache,
    pub keys: Keys,
    /// When they were last read, and whether the last read met a lock.
    pub keys_read: KeysRead,
    /// When something last used it (the picker, the explorer, completion, a run).
    pub used: Instant,
    /// The database's schema tree in the explorer, as the profile's own has.
    pub tree: Tree,
    /// Its current session opened although the server did not keep it read-only: what the
    /// server reported and answered, for the session view. Cleared when the session ends or
    /// opens again.
    pub read_only_unconfirmed: Option<String>,
    /// What its current session found its server to be (`DbEvent::Server`); `None` until it
    /// says, and from when that session ends (lost, failed, closed for being idle) or opens
    /// again.
    pub facts: Option<std::sync::Arc<datarig_core::engine::ServerFacts>>,
}

#[derive(Default)]
pub struct ConnectionManager {
    conns: HashMap<ProfileId, ProfileConn>,
    /// Last generation handed out (shared by all profiles, never reused).
    generation: u64,
    /// Metadata sessions in other databases.
    aux: Vec<AuxMeta>,
    aux_seq: u64,
}

impl ConnectionManager {
    pub fn get(&self, id: ProfileId) -> Option<&ProfileConn> {
        self.conns.get(&id)
    }

    pub fn get_mut(&mut self, id: ProfileId) -> Option<&mut ProfileConn> {
        self.conns.get_mut(&id)
    }

    /// The connection of profile `id`, created disconnected on first use.
    pub fn entry(&mut self, id: ProfileId) -> &mut ProfileConn {
        self.conns.entry(id).or_insert_with(ProfileConn::new)
    }

    /// Forget profile `id`'s connection (its sessions must be closed already).
    pub fn remove(&mut self, id: ProfileId) -> Option<ProfileConn> {
        self.conns.remove(&id)
    }

    /// Start a new generation for profile `id`: whatever its older attempts send from now on
    /// is dropped.
    pub fn next_generation(&mut self, id: ProfileId) -> u64 {
        self.generation += 1;
        let generation = self.generation;
        let c = self.entry(id);
        c.generation = generation;
        c.encryption = None;
        c.extension_functions = None;
        c.read_only_unconfirmed = None;
        c.facts = None;
        c.two_engines = false;
        c.explain = None;
        c.edit = None;
        generation
    }

    /// An event of generation `generation` of profile `id` belongs to its current attempt.
    pub fn is_current(&self, id: ProfileId, generation: u64) -> bool {
        self.conns.get(&id).is_some_and(|c| c.generation == generation)
    }

    pub fn state(&self, id: ProfileId) -> NodeState {
        self.conns.get(&id).map_or(NodeState::Disconnected, ProfileConn::state)
    }

    pub fn is_connected(&self, id: ProfileId) -> bool {
        self.conns.get(&id).is_some_and(|c| c.connected)
    }

    /// The most recently started attempt of any profile.
    pub fn attempt(&self) -> Option<&Connecting> {
        self.conns.values().filter_map(|c| c.connecting.as_ref()).max_by_key(|c| c.started)
    }

    /// Profiles with an attempt in progress.
    pub fn connecting(&self) -> impl Iterator<Item = (ProfileId, &Connecting)> {
        self.conns.iter().filter_map(|(id, c)| c.connecting.as_ref().map(|a| (*id, a)))
    }

    /// The number of the read of the completion catalog of `profile` in `database` (`None`:
    /// the profile's own); 0 when it has none.
    pub fn catalog_read_in(&self, profile: Option<ProfileId>, database: Option<&str>) -> u64 {
        match database {
            None => profile.and_then(|id| self.conns.get(&id)).map_or(0, |c| c.catalog.read()),
            Some(d) => profile.and_then(|p| self.aux(p, d)).map_or(0, |a| a.catalog.read()),
        }
    }

    /// The completion catalog of profile `id` (empty when it has none).
    pub fn catalog(&self, id: Option<ProfileId>) -> &Catalog {
        id.and_then(|id| self.conns.get(&id)).map_or(&EMPTY_CATALOG, |c| &c.catalog)
    }

    /// The metadata session of `profile` in `database`, if one was opened.
    pub fn aux(&self, profile: ProfileId, database: &str) -> Option<&AuxMeta> {
        self.aux.iter().find(|a| a.profile == profile && a.database == database)
    }

    /// The metadata session of `profile` in `database`, to change.
    pub fn aux_mut(&mut self, profile: ProfileId, database: &str) -> Option<&mut AuxMeta> {
        self.aux.iter_mut().find(|a| a.profile == profile && a.database == database)
    }

    /// The aux session with id `id`, to read.
    pub fn aux_by_id_ref(&self, id: u64) -> Option<&AuxMeta> {
        self.aux.iter().find(|a| a.id == id)
    }

    /// The aux session with id `id`.
    pub fn aux_by_id(&mut self, id: u64) -> Option<&mut AuxMeta> {
        self.aux.iter_mut().find(|a| a.id == id)
    }

    /// A new aux entry of `profile` in `database` (its session set by the caller); its id.
    pub fn add_aux(&mut self, profile: ProfileId, database: &str, now: Instant) -> u64 {
        self.aux_seq += 1;
        let id = self.aux_seq;
        self.aux.push(AuxMeta {
            id,
            profile,
            database: database.to_string(),
            session: None,
            schemas: None,
            catalog: Stamped::default(),
            checks: ChecksCache::new(),
            keys: Keys::Unknown,
            keys_read: KeysRead::default(),
            used: now,
            tree: Tree::new(),
            read_only_unconfirmed: None,
            facts: None,
        });
        id
    }

    /// A new id for aux `id`, whose session opens again (what the old one still sends is
    /// dropped); the new id.
    pub fn renew_aux(&mut self, id: u64) -> Option<u64> {
        self.aux_seq += 1;
        let next = self.aux_seq;
        let a = self.aux.iter_mut().find(|a| a.id == id)?;
        a.id = next;
        a.read_only_unconfirmed = None;
        a.facts = None;
        Some(next)
    }

    /// The aux sessions, to read.
    pub fn auxes(&self) -> impl Iterator<Item = &AuxMeta> {
        self.aux.iter()
    }

    /// Close and forget the aux sessions of `profile` (every profile: `None`).
    pub fn close_aux(&mut self, profile: Option<ProfileId>) {
        let (gone, keep): (Vec<AuxMeta>, Vec<AuxMeta>) =
            std::mem::take(&mut self.aux).into_iter().partition(|a| profile.is_none_or(|p| a.profile == p));
        self.aux = keep;
        for a in gone {
            if let Some(s) = a.session {
                s.close();
            }
        }
    }

    /// The keys that apply to a result of a tab of `profile` in `database` (`None`: the
    /// profile's own): another database's only from its own session, never the profile's
    /// (table ids of one database mean nothing in another); unknown until read.
    pub fn keys_in(&self, profile: Option<ProfileId>, database: Option<&str>) -> &Keys {
        let Some(p) = profile else { return &UNKNOWN_KEYS };
        match database {
            None => self.conns.get(&p).map_or(&UNKNOWN_KEYS, |c| &c.keys),
            Some(d) => self.aux(p, d).map_or(&UNKNOWN_KEYS, |a| &a.keys),
        }
    }

    /// The completion catalog of `profile` in `database` (`None`: the profile's own); empty
    /// while another database's is not read.
    pub fn catalog_in(&self, profile: Option<ProfileId>, database: Option<&str>) -> &Catalog {
        match database {
            None => self.catalog(profile),
            Some(d) => profile.and_then(|p| self.aux(p, d)).map_or(&EMPTY_CATALOG, |a| &a.catalog),
        }
    }

    /// The checks' values completion knows of `profile` in `database` (`None`: the profile's
    /// own), if it has a connection there.
    pub fn checks_in(&self, profile: ProfileId, database: Option<&str>) -> Option<&ChecksCache> {
        match database {
            None => self.conns.get(&profile).map(|c| &c.checks),
            Some(d) => self.aux(profile, d).map(|a| &a.checks),
        }
    }

    /// Forget the checks' values completion knows of `profile`, in every database (DDL ran).
    pub fn forget_checks(&mut self, profile: ProfileId) {
        if let Some(c) = self.conns.get_mut(&profile) {
            c.checks.clear();
        }
        for a in self.aux.iter_mut().filter(|a| a.profile == profile) {
            a.checks.clear();
        }
    }

    /// [`ConnectionManager::checks_in`], to change.
    pub fn checks_in_mut(&mut self, profile: ProfileId, database: Option<&str>) -> Option<&mut ChecksCache> {
        match database {
            None => self.conns.get_mut(&profile).map(|c| &mut c.checks),
            Some(d) => self.aux_mut(profile, d).map(|a| &mut a.checks),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (ProfileId, &ProfileConn)> {
        self.conns.iter().map(|(id, c)| (*id, c))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (ProfileId, &mut ProfileConn)> {
        self.conns.iter_mut().map(|(id, c)| (*id, c))
    }
}
