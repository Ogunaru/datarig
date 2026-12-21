//! Exporting several tables of one schema without a tab (asked for in the explorer): each table
//! to a file of its own, written exactly as a table tab's export of every row writes it (the same
//! writer, `.partial` then its name, never over a file the user did not agree to replace).
//!
//! **One job at a time**, on a query session of its own for the profile ([`EventTarget::Export`],
//! generation-checked; the same session plan, read-only rule and time zone as a tab's, in the
//! chosen database), closed when the job ends, whatever ends it. The tables are read one after
//! another: the table's structure on the metadata session (its key), its columns with a peek of
//! no row on the job's session, then by its key in chunks when it has one that fits and is a
//! table, else with one `SELECT *` that gives up behind another session's lock after
//! [`keyset::LOCK_WAIT_SECS`] ([`ExportGuard::RepeatableBounded`]). A view (anything ticked
//! that is not a table) is always one statement, which is not on the allowlist of statements the
//! app runs on its own: the job starts only once the user agreed to it (one question for the
//! job, [`TablesRefused::NeedsConfirm`], with a read-only or prod-like environment's reason),
//! reads it bounded as well ([`ExportGuard::ConfirmedBounded`]), and its writer takes its
//! columns from that read.
//!
//! **Outcomes**: every table ends exactly once (done, failed, cancelled, or not run because the
//! job stopped first), and the job once ([`TablesJob::ended`]). A failure of the table itself
//! (no permission, a value its format refuses, its columns changed, a lock in the way: "busy", a
//! view that fails, the table gone, an UPDATE without a key) is recorded and the job goes on; a
//! failure of the files (a full disk, the folder gone, a file in the way), of the session, or
//! one not known to be the table's stops it.

use super::*;
use datarig_core::driver::{PeekedRows, SessionContext, SessionValues};
use datarig_core::engine::ServerFacts;
use datarig_core::export::tables::{Kind as TableKind, file_names};
use std::collections::HashSet;
use std::sync::Arc;

/// Where the files of an explorer export go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TablesTarget {
    /// A folder (absolute): a file per table, named by [`file_names`]. Made when the export
    /// starts if it is not there (its parent must be); one that is there is used.
    Folder(PathBuf),
    /// The file of the one table exported (absolute).
    File(PathBuf),
}

/// An export of tables of one schema: what [`App::start_tables_export`] takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TablesRequest {
    pub profile: ProfileId,
    /// The database node the tables are in (`None`, or the profile's own: its own database).
    pub database: Option<String>,
    /// The schema (MySQL and MariaDB: the database).
    pub schema: String,
    /// The tables ticked, in the order they are exported, with what each is.
    pub tables: Vec<(String, TableKind)>,
    pub format: ExportFormat,
    /// CSV's options (and the header line of TSV, the NULL text of Excel), as the dialog gives.
    pub csv: Delimited,
    pub target: TablesTarget,
    /// The files already there the user agreed to replace ([`App::check_tables_targets`]);
    /// any other file in the way is never replaced.
    pub replace: HashSet<PathBuf>,
    /// The user agreed to what the one question before the export asks
    /// ([`TablesRefused::NeedsConfirm`]).
    pub confirmed: bool,
}

/// Why an explorer export did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TablesRefused {
    /// One runs already.
    Running,
    /// No table is ticked.
    NoTables,
    /// A file target takes one table.
    OneFileManyTables,
    /// The profile is not connected.
    NotConnected,
    /// Its driver cannot read a table for an export.
    Unsupported,
    /// CSV's options cannot be written.
    BadCsv(BadDelimited),
    /// A session of the profile may not open now (why: [`App::session_checks`]).
    Checks(Notice),
    /// Asked once for the whole job, then started again with [`TablesRequest::confirmed`].
    NeedsConfirm(TablesConfirm),
}

/// What the one question before an explorer export asks to agree to, each reason with the
/// objects it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TablesConfirm {
    /// The views (anything ticked that is not a table): their `SELECT *` is not a plain read
    /// the app runs on its own, and reading one runs its query on the server.
    pub views: Vec<String>,
    /// The environment, when read-only or prod-like, and its tables that may be read in one
    /// statement (no usable key of theirs is known), each holding a read lock while read.
    pub environment: Option<(String, Vec<String>)>,
}

impl TablesConfirm {
    /// The reasons, in words.
    pub fn reasons(&self) -> Vec<Msg> {
        let mut out = Vec::new();
        if !self.views.is_empty() {
            out.push(Msg::ExportTablesConfirmViews { count: self.views.len() as u64 });
        }
        if let Some((environment, tables)) = &self.environment {
            let environment = environment.clone();
            out.push(Msg::ExportTablesConfirmEnvironment { count: tables.len() as u64, environment });
        }
        out
    }
}

impl TablesRefused {
    /// What the status bar says; `None` for the question the caller asks instead.
    pub fn notice(&self) -> Option<Notice> {
        let label = match self {
            TablesRefused::Running => Label::ExportTablesRunning,
            TablesRefused::NoTables => Label::ExportTablesNone,
            TablesRefused::OneFileManyTables => Label::ExportTablesOneFile,
            TablesRefused::NotConnected => Label::ExportTablesNotConnected,
            TablesRefused::Unsupported => Label::ExportTablesUnsupported,
            TablesRefused::BadCsv(BadDelimited::Delimiter) => Label::ExportBadDelimiter,
            TablesRefused::BadCsv(BadDelimited::Null) => Label::ExportBadNull,
            TablesRefused::Checks(n) => return Some(n.clone()),
            TablesRefused::NeedsConfirm { .. } => return None,
        };
        Some(Notice::new(label, Level::Warning))
    }
}

/// Where a table of an explorer export is, or what it came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableState {
    Waiting,
    /// Being read: the rows and bytes written so far.
    Running {
        rows: u64,
        bytes: u64,
    },
    Done {
        rows: u64,
        bytes: u64,
        path: PathBuf,
    },
    /// Failed (`reason` in words); the partial file with the rows written, when any was kept.
    Failed {
        reason: String,
        rows: u64,
        partial: Option<PathBuf>,
    },
    /// Stopped by the user: the partial file with the rows written, when any was kept.
    Cancelled {
        rows: u64,
        partial: Option<PathBuf>,
    },
    /// Not exported: the job stopped before it.
    NotRun,
}

/// A table of an explorer export.
#[derive(Clone, Debug)]
pub struct TableRun {
    pub name: String,
    pub kind: TableKind,
    /// Its file.
    pub path: PathBuf,
    /// The server's estimate of its rows, once its structure said it.
    pub estimate: Option<u64>,
    /// Read by its key in chunks (`Some(true)`) or with one statement (`Some(false)`), once
    /// known.
    pub keyset: Option<bool>,
    pub state: TableState,
}

/// What the job waits for.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// The folder being made.
    Folder,
    /// The current table's structure, from the metadata session of that generation (or the
    /// other database's session of that id).
    Structure(Via),
    /// The current table's columns (the peek `query`).
    Columns,
    /// Its writer opens the file.
    Preflight,
    /// Its rows are read.
    Reading,
    /// Its writer was told how the reads ended.
    Ending,
    /// Nothing: between tables, or ended.
    Idle,
}

/// The metadata session a structure was asked of.
#[derive(Debug, PartialEq, Eq)]
enum Via {
    Meta(u64),
    Aux(u64),
}

/// Why the job stops before its last table.
#[derive(Debug)]
enum Stop {
    Cancel,
    /// A failure of the files or the session: the next tables would fail the same way.
    Fatal,
}

/// The writer of the current table.
struct TableWriter {
    id: u64,
    ctl: CtlSender,
    thread: Option<std::thread::JoinHandle<()>>,
    /// It has every row and is finishing its file (a workbook is assembled then): a stop drops
    /// the file instead of finishing it.
    finishing: bool,
}

/// An explorer export: its tables and how far it got ([`App::tables_export`]).
pub struct TablesJob {
    pub id: u64,
    pub profile: ProfileId,
    /// The database it reads in, when not the profile's own.
    pub database: Option<String>,
    pub schema: String,
    pub format: ExportFormat,
    pub tables: Vec<TableRun>,
    pub started: Instant,
    /// When it ended (its one terminal event); `None` while it runs.
    pub ended: Option<Instant>,
    csv: Delimited,
    replace: HashSet<PathBuf>,
    confirmed: bool,
    /// The environment asks before a read in one statement.
    asks: bool,
    current: Option<usize>,
    step: Step,
    stop: Option<Stop>,
    session: Option<Session>,
    generation: u64,
    language: Option<Language>,
    values: Option<SessionValues>,
    facts: Option<Arc<ServerFacts>>,
    /// The id of the last peek or statement sent: an answer of another is late.
    query: u64,
    structure: Option<TableStructure>,
    plan: Option<Plan>,
    last_chunk: Option<String>,
    writer: Option<TableWriter>,
}

impl TablesJob {
    /// The generation of its session: events of another are dropped.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The table being exported.
    pub fn current(&self) -> Option<usize> {
        self.current.filter(|_| self.ended.is_none())
    }

    /// Rows written so far, in every table.
    pub fn rows(&self) -> u64 {
        self.tables
            .iter()
            .map(|t| match &t.state {
                TableState::Running { rows, .. }
                | TableState::Done { rows, .. }
                | TableState::Failed { rows, .. }
                | TableState::Cancelled { rows, .. } => *rows,
                TableState::Waiting | TableState::NotRun => 0,
            })
            .sum()
    }

    /// Tables exported, failed (or cancelled), and not exported.
    pub fn counts(&self) -> (u64, u64, u64) {
        let n = |f: fn(&TableState) -> bool| self.tables.iter().filter(|t| f(&t.state)).count() as u64;
        (
            n(|s| matches!(s, TableState::Done { .. })),
            n(|s| matches!(s, TableState::Failed { .. } | TableState::Cancelled { .. })),
            n(|s| matches!(s, TableState::NotRun)),
        )
    }
}

/// What a worker of the explorer's export answers ([`AppEvent::Tables`]).
#[derive(Debug)]
pub enum TablesEvent {
    /// The writer of a table.
    Writer { writer: u64, news: ExportNews },
    /// The folder of job `job` was made (or is there), or why not.
    Folder { job: u64, result: Result<(), Failure> },
    /// The files of check `check` that are there.
    Targets { check: u64, found: Vec<PathBuf> },
}

/// Whether a failure of the job's reads of a table is the table's own: the job goes on.
fn table_level(e: &DbError) -> bool {
    matches!(
        e,
        DbError::Server(_)
            | DbError::LockTimeout(_)
            | DbError::LockBusy(_)
            | DbError::ServerLockTimeout(_)
            | DbError::NotRepeatable(_)
            | DbError::NotSupported
            | DbError::ReadWriteRefused
            | DbError::SchemaChanged
    )
}

/// Whether a table's failure stops the job: the files or the session failed, or what failed is
/// not known to be the table's own.
fn stops(why: &Failure) -> bool {
    match why {
        Failure::SchemaChanged
        | Failure::NotWhole(_)
        | Failure::Key
        | Failure::TooLong(_)
        | Failure::BadValue(_)
        | Failure::Refused(_) => false,
        Failure::Db(e) => !table_level(e),
        _ => true,
    }
}

impl App {
    /// The explorer's export: the one running, else the last one (until another starts).
    pub fn tables_export(&self) -> Option<&TablesJob> {
        self.exports.tables.as_ref()
    }

    /// An explorer export runs.
    pub fn tables_exporting(&self) -> bool {
        self.exports.tables.as_ref().is_some_and(|j| j.ended.is_none())
    }

    /// The profile of the explorer's export that runs.
    pub(in crate::app) fn tables_export_profile(&self) -> Option<ProfileId> {
        self.exports.tables.as_ref().filter(|j| j.ended.is_none()).map(|j| j.profile)
    }

    /// An explorer export runs on profile `id`.
    pub(in crate::app) fn tables_exporting_on(&self, id: ProfileId) -> bool {
        self.exports.tables.as_ref().is_some_and(|j| j.ended.is_none() && j.profile == id)
    }

    /// The files `req` writes, in its tables' order.
    pub fn tables_targets(&self, req: &TablesRequest) -> Vec<PathBuf> {
        match &req.target {
            TablesTarget::File(p) => vec![p.clone()],
            TablesTarget::Folder(f) => {
                let names: Vec<&str> = req.tables.iter().map(|(n, _)| n.as_str()).collect();
                file_names(None, &names, req.format.extension()).into_iter().map(|n| f.join(n.name)).collect()
            }
        }
    }

    /// Look on a worker for the files of `req` that are there already (anything at the path,
    /// and a path that cannot be looked at): the answer is [`App::tables_targets_found`] of
    /// the returned check.
    pub fn check_tables_targets(&mut self, req: &TablesRequest) -> u64 {
        self.exports.seq += 1;
        let check = self.exports.seq;
        self.exports.targets = None;
        let (paths, out) = (self.tables_targets(req), self.export_out());
        let thread_out = out.clone();
        let spawned = std::thread::Builder::new().name("datarig-export".into()).spawn(move || {
            let found = paths
                .into_iter()
                .filter(|p| !matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
                .collect();
            thread_out.send(AppEvent::Tables(TablesEvent::Targets { check, found }));
        });
        if spawned.is_err() {
            // Nothing could be looked at: every file counts as there.
            let found = self.tables_targets(req);
            out.send(AppEvent::Tables(TablesEvent::Targets { check, found }));
        }
        check
    }

    /// The files check `check` found there; `None` until it answered.
    pub fn tables_targets_found(&self, check: u64) -> Option<&[PathBuf]> {
        self.exports.targets.as_ref().filter(|(c, _)| *c == check).map(|(_, f)| f.as_slice())
    }

    /// The tables of `req` that may be read in one statement: those whose structure the
    /// explorer holds no key of that fits (the views are asked about on their own).
    fn tables_maybe_one_statement(&self, req: &TablesRequest, database: Option<&str>) -> Vec<String> {
        let tree = match database {
            None => self.conns.get(req.profile).map(|c| &c.tree),
            Some(d) => self.conns.aux(req.profile, d).map(|a| &a.tree),
        };
        req.tables
            .iter()
            .filter(|(name, kind)| {
                let keyed = || {
                    let view = tree.and_then(|t| t.structures.get(&(req.schema.clone(), name.clone())));
                    matches!(view.map(|v| &v.structure), Some(crate::widgets::tree::Structure::Loaded(s))
                        if keyset::table_key(s).is_ok())
                };
                table_like(kind) && !keyed()
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Start the explorer export `req`, or why not. Its session opens now; its folder is made
    /// (when it is not there) on a worker before the first table.
    pub fn start_tables_export(&mut self, req: TablesRequest) -> Result<(), TablesRefused> {
        if self.tables_exporting() {
            return Err(TablesRefused::Running);
        }
        if req.tables.is_empty() {
            return Err(TablesRefused::NoTables);
        }
        if matches!(req.target, TablesTarget::File(_)) && req.tables.len() != 1 {
            return Err(TablesRefused::OneFileManyTables);
        }
        if req.format == ExportFormat::Csv
            && let Err(e) = req.csv.check()
        {
            return Err(TablesRefused::BadCsv(e));
        }
        let pid = req.profile;
        let Some(cfg) = self.conns.get(pid).filter(|c| c.connected).and_then(|c| c.resolved.clone()) else {
            return Err(TablesRefused::NotConnected);
        };
        if !self.profile_capabilities(Some(pid)).is_some_and(|c| c.export) {
            return Err(TablesRefused::Unsupported);
        }
        self.session_checks(&cfg).map_err(TablesRefused::Checks)?;
        let context: SessionContext = self.session_context(pid, req.database.clone(), None);
        let database = context.database.clone();
        let rules = self.rules_of(pid);
        let asks = rules.read_only || rules.confirm.writes();
        if !req.confirmed {
            let views: Vec<String> =
                req.tables.iter().filter(|(_, k)| !table_like(k)).map(|(n, _)| n.clone()).collect();
            let tables = if asks { self.tables_maybe_one_statement(&req, database.as_deref()) } else { Vec::new() };
            let name = || self.environment_name(pid).unwrap_or_else(|| datarig_core::policy::DEFAULT.to_string());
            let environment = (!tables.is_empty()).then(|| (name(), tables));
            if !views.is_empty() || environment.is_some() {
                return Err(TablesRefused::NeedsConfirm(TablesConfirm { views, environment }));
            }
        }
        self.exports.seq += 1;
        let id = self.exports.seq;
        let generation = self.tabs.next_generation();
        let Some(session) = self.open_session(&cfg, SessionRole::Query, EventTarget::Export(id), generation, context)
        else {
            return Err(TablesRefused::NotConnected);
        };
        if let Some(db) = &database {
            self.ensure_aux(pid, db);
        }
        let paths = self.tables_targets(&req);
        let tables = req
            .tables
            .iter()
            .zip(paths)
            .map(|((name, kind), path)| TableRun {
                name: name.clone(),
                kind: kind.clone(),
                path,
                estimate: None,
                keyset: None,
                state: TableState::Waiting,
            })
            .collect();
        let folder = match &req.target {
            TablesTarget::Folder(f) => Some(f.clone()),
            TablesTarget::File(_) => None,
        };
        let job = TablesJob {
            id,
            profile: pid,
            database,
            schema: req.schema,
            format: req.format,
            tables,
            started: self.now(),
            ended: None,
            csv: req.csv,
            replace: req.replace,
            confirmed: req.confirmed,
            asks,
            current: None,
            step: Step::Idle,
            stop: None,
            session: Some(session),
            generation,
            language: None,
            values: None,
            facts: None,
            query: 0,
            structure: None,
            plan: None,
            last_chunk: None,
            writer: None,
        };
        self.exports.tables = Some(job);
        match folder {
            Some(folder) => self.tables_make_folder(id, folder),
            None => self.tables_next(),
        }
        Ok(())
    }

    /// Make `folder` on a worker (a folder there already is used); job `id` goes on when it
    /// answers.
    fn tables_make_folder(&mut self, id: u64, folder: PathBuf) {
        if let Some(j) = self.exports.tables.as_mut() {
            j.step = Step::Folder;
        }
        let out = self.export_out();
        let thread_out = out.clone();
        let made = folder.clone();
        let spawned = std::thread::Builder::new().name("datarig-export".into()).spawn(move || {
            let result = match std::fs::create_dir(&made) {
                Ok(()) => {
                    if let Some(parent) = made.parent() {
                        datarig_core::fsutil::sync_dir(parent);
                    }
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && made.is_dir() => Ok(()),
                Err(e) => Err(Failure::Folder(Fault::io_at(&e, &made), made.clone())),
            };
            thread_out.send(AppEvent::Tables(TablesEvent::Folder { job: id, result }));
        });
        if spawned.is_err() {
            let result = Err(Failure::Internal);
            out.send(AppEvent::Tables(TablesEvent::Folder { job: id, result }));
        }
    }

    /// A worker of the explorer's export answered.
    pub(in crate::app) fn on_tables_event(&mut self, ev: TablesEvent) {
        match ev {
            TablesEvent::Targets { check, found } => {
                self.exports.targets = Some((check, found));
                self.tables_targets_came(check);
            }
            TablesEvent::Folder { job, result } => {
                let ours = self.exports.tables.as_ref().is_some_and(|j| j.id == job && j.step == Step::Folder);
                if !ours {
                    return;
                }
                match result {
                    Ok(()) => self.tables_next(),
                    // The first table fails with it: nothing can be written.
                    Err(why) => {
                        if let Some(j) = self.exports.tables.as_mut() {
                            j.current = Some(0);
                            j.stop = Some(Stop::Fatal);
                        }
                        self.tables_failed(why, 0, None);
                    }
                }
            }
            TablesEvent::Writer { writer, news } => self.tables_writer_news(writer, news),
        }
    }

    /// The next table, or the end.
    fn tables_next(&mut self) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        j.step = Step::Idle;
        (j.structure, j.plan, j.last_chunk) = (None, None, None);
        let next = j.current.map_or(0, |c| c + 1);
        if j.stop.is_some() || next >= j.tables.len() {
            return self.tables_end();
        }
        j.current = Some(next);
        j.tables[next].state = TableState::Running { rows: 0, bytes: 0 };
        let (pid, database, schema) = (j.profile, j.database.clone(), j.schema.clone());
        let (table, like) = (j.tables[next].name.clone(), table_like(&j.tables[next].kind));
        // A view (anything but a table) is always one statement, off the allowlist: agreed to
        // before the job started, its columns taken from its read.
        if !like {
            // Never read without that agreement (it is asked before the job starts).
            if !self.exports.tables.as_ref().is_some_and(|j| j.confirmed) {
                let reason = self.i18n.label(Label::ExportTablesNotConfirmed).to_string();
                return self.tables_table_failed_with(reason, false);
            }
            let plan = Plan::Stream { sql: self.tables_select(), guard: ExportGuard::ConfirmedBounded };
            return self.tables_launch(plan, None);
        }
        if !self.structure_on(pid) {
            return self.tables_columns();
        }
        let cmd = DbCommand::LoadStructure { schema, table };
        let via = match &database {
            None => self.conns.get(pid).filter(|c| c.meta.is_some()).map(|c| Via::Meta(c.generation)),
            Some(db) => {
                self.ensure_aux(pid, db);
                self.conns.aux(pid, db).filter(|a| a.session.is_some()).map(|a| Via::Aux(a.id))
            }
        };
        let Some(via) = via else { return self.tables_columns() };
        let session = match &database {
            None => self.conns.get(pid).and_then(|c| c.meta.as_ref()),
            Some(db) => self.conns.aux(pid, db).and_then(|a| a.session.as_ref()),
        };
        if let Some(s) = session {
            s.send(cmd);
        }
        self.touch_profile(pid);
        if let Some(j) = self.exports.tables.as_mut() {
            j.step = Step::Structure(via);
        }
    }

    /// The structure of `schema.table` of `profile` in `database` (`None`: its own) came: the
    /// table the explorer's export waits for goes on with it (none when it could not be read).
    pub(in crate::app) fn tables_structure_came(
        &mut self,
        profile: ProfileId,
        database: Option<&str>,
        schema: &str,
        table: &str,
        result: Result<&TableStructure, &DbError>,
    ) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        let waits = matches!(j.step, Step::Structure(_))
            && j.profile == profile
            && j.database.as_deref() == database
            && j.schema == schema
            && j.current.is_some_and(|c| j.tables[c].name == table);
        if !waits {
            return;
        }
        if let (Ok(s), Some(c)) = (result, j.current) {
            j.tables[c].estimate = s.estimated_rows;
            j.structure = Some(s.clone());
        }
        self.tables_columns();
    }

    /// The current table's columns: a peek of no row of its `SELECT *` on the job's session.
    /// A peek waits at most `COUNT_LOCK_WAIT` (2 s) for a lock, less than the read's own bound:
    /// a table another session locks fails as busy sooner, never later.
    fn tables_columns(&mut self) {
        let sql = self.tables_select();
        let Some(j) = self.exports.tables.as_mut() else { return };
        j.step = Step::Columns;
        j.query += 1;
        if let Some(s) = &j.session {
            s.send(DbCommand::Peek { id: j.query, sql, max_rows: 0 });
        }
    }

    /// The language of the job's session.
    fn tables_language(&self) -> Language {
        let profile = self.exports.tables.as_ref().map(|j| j.profile);
        let language = self.exports.tables.as_ref().and_then(|j| j.language);
        language.unwrap_or_else(|| self.profile_language(profile))
    }

    /// The SQL dialect of the job's session, or `None` for non-SQL languages.
    fn tables_dialect(&self) -> Option<Dialect> {
        self.tables_language().sql_dialect()
    }

    /// The current table's own `SELECT *`.
    fn tables_select(&self) -> String {
        let Some(d) = self.tables_dialect() else { return String::new() };
        let Some(j) = self.exports.tables.as_ref() else { return String::new() };
        let Some(c) = j.current else { return String::new() };
        TableRef { schema: j.schema.clone(), name: j.tables[c].name.clone() }.query(d)
    }

    /// An event of the job's session (its generation checked).
    pub(in crate::app) fn tables_session_event(&mut self, ev: DbEvent) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        match ev {
            DbEvent::Server(facts) => j.facts = Some(facts),
            DbEvent::SessionValues(v) => j.values = Some(v),
            DbEvent::Language(l) => j.language = Some(l),
            DbEvent::Peeked { id, result } if id == j.query && j.step == Step::Columns => self.tables_peeked(result),
            DbEvent::Exported { id, result, cancelled } if id == j.query && j.step == Step::Reading => {
                self.tables_exported(result, cancelled)
            }
            DbEvent::Lost { .. } | DbEvent::ConnectFailed { .. } => {
                let lost = matches!(ev, DbEvent::Lost { .. });
                if let Some(s) = j.session.take() {
                    s.close();
                }
                let drops = match self.tables_language().engine().spec().export {
                    Fact::Known(rules) => rules.drops_slow_readers(),
                    Fact::No(_) | Fact::Unknown(_) => false,
                };
                let why = if lost && drops { Failure::MySqlLost } else { Failure::SessionEnded };
                self.tables_fatal(why);
            }
            _ => {}
        }
    }

    /// The current table's columns came: its plan and its writer, or why it fails.
    fn tables_peeked(&mut self, result: Result<PeekedRows, DbError>) {
        let peeked = match result {
            Ok(p) => p,
            Err(e) => {
                let stop = !table_level(&e);
                return self.tables_table_failed(Failure::Db(e), stop);
            }
        };
        let Some(d) = self.tables_dialect() else {
            return self.tables_table_failed(Failure::Db(DbError::NotSupported), true);
        };
        let Some(j) = self.exports.tables.as_ref() else { return };
        let Some(c) = j.current else { return };
        let metas = self.tables_marked(peeked.columns);
        let keyset = match (&j.structure, &d.engine().spec().export) {
            (Some(s), Fact::Known(rules)) => {
                let text_ok = rules.text_read_whole(j.values.as_ref());
                let visible: Vec<String> = s.columns.iter().filter(|c| !c.invisible).map(|c| c.name.clone()).collect();
                keyset::table_key(s)
                    .and_then(|key| Keyset::new(d, &j.schema, &j.tables[c].name, &key, &metas, &visible, text_ok))
                    .ok()
            }
            _ => None,
        };
        if keyset.is_none() && j.asks && !j.confirmed {
            let reason = self.i18n.label(Label::ExportTablesNotConfirmed).to_string();
            return self.tables_table_failed_with(reason, false);
        }
        let spec = match self.tables_spec(&metas) {
            Ok(s) => s,
            Err(reason) => return self.tables_table_failed_with(reason, false),
        };
        let plan = match keyset {
            Some(k) => Plan::Keyset(k),
            None => Plan::Stream { sql: self.tables_select(), guard: ExportGuard::RepeatableBounded },
        };
        self.tables_launch(plan, Some(spec));
    }

    /// The current table's writer, reading by `plan`, writing as `spec` says (`None`: as
    /// [`App::tables_spec`] makes it of its statement's columns once they come).
    fn tables_launch(&mut self, plan: Plan, spec: Option<Spec>) {
        let out = self.export_out();
        self.exports.seq += 1;
        let writer = self.exports.seq;
        let Some(j) = self.exports.tables.as_mut() else { return };
        let Some(c) = j.current else { return };
        let path = j.tables[c].path.clone();
        let overwrite = j.replace.contains(&path);
        j.tables[c].keyset = Some(matches!(plan, Plan::Keyset(_)));
        j.plan = Some(plan);
        j.step = Step::Preflight;
        let (ctl, thread) = spawn_writer(writer, To::Tables, spec, path, overwrite, None, Source::Db(None), out);
        j.writer = Some(TableWriter { id: writer, ctl, thread, finishing: false });
    }

    /// `metas` with the text columns the catalogue says hold JSON marked, as a table tab's
    /// result marks them.
    fn tables_marked(&self, mut metas: Vec<ColumnMeta>) -> Vec<ColumnMeta> {
        let Some(j) = self.exports.tables.as_ref() else { return metas };
        let keys = self.conns.keys_in(Some(j.profile), j.database.as_deref()).catalog();
        for m in metas.iter_mut() {
            let text = m.kind == datarig_core::driver::ValueKind::Text;
            if !m.json && text && keys.is_some_and(|k| k.json(m.origin.as_ref())) {
                m.json = true;
            }
        }
        metas
    }

    /// How the current table's columns `metas` (every one, in order) are written, or why not in
    /// words: as a table tab's export of every row writes its result's.
    fn tables_spec(&self, metas: &[ColumnMeta]) -> Result<Spec, String> {
        let Some(d) = self.tables_dialect() else { return Err(String::new()) };
        let Some(j) = self.exports.tables.as_ref() else { return Err(String::new()) };
        let keys = self.conns.keys_in(Some(j.profile), j.database.as_deref()).catalog();
        let sql = self.tables_select();
        let offsets = match &j.facts {
            Some(f) => d.engine().spec().values.zoned_literal(f),
            None => Fact::Unknown(datarig_core::engine::Why::NotChecked),
        };
        let read_in = ReadIn::first(j.values.as_ref());
        let source: Vec<&ColumnMeta> = metas.iter().collect();
        let pick: Vec<usize> = (0..metas.len()).collect();
        // The driver says each value's storage class on an engine whose values have one.
        let literals = d.engine().spec().values.literal_class(Kind::Text, "").is_some();
        self.spec_from(SpecFrom {
            format: j.format,
            csv: &j.csv,
            source: &source,
            pick: &pick,
            dialect: d,
            judged: d,
            offsets,
            keys,
            sql: &sql,
            read_in: &read_in,
            literals,
            held: None,
        })
        .map_err(|n| n.render(&self.i18n).to_string())
    }

    /// The columns of the current table's one statement came (a view's): its writer gets the
    /// spec made of them, or fails the table with why.
    fn tables_columns_came(&mut self, cols: Vec<ColumnMeta>) {
        let metas = self.tables_marked(cols);
        let word = match self.tables_spec(&metas) {
            Ok(spec) => Ctl::Spec(Box::new(spec)),
            Err(reason) => Ctl::Fail(Failure::Refused(reason)),
        };
        if let Some(w) = self.exports.tables.as_ref().and_then(|j| j.writer.as_ref()) {
            let _ = w.ctl.send(word);
        }
    }

    /// Send the current table's next statement (`sql`) with a channel of its own, handed to its
    /// writer.
    fn tables_send(&mut self, sql: String, guard: ExportGuard) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        if j.writer.is_none() || j.session.is_none() {
            return;
        }
        j.query += 1;
        j.step = Step::Reading;
        let (sink, rx) = tokio::sync::mpsc::channel(CHANNEL_BATCHES);
        if let Some(w) = &j.writer {
            let _ = w.ctl.send(Ctl::Rows(rx));
        }
        if let Some(s) = &j.session {
            s.send(DbCommand::Export { id: j.query, sql, guard, sink, batch: BATCH_ROWS });
        }
    }

    /// The session answered a statement of the current table: its next chunk, or the end.
    fn tables_exported(&mut self, result: Result<ExportRead, DbError>, cancelled: bool) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        let cancel = matches!(j.stop, Some(Stop::Cancel));
        let next = match (&result, &j.plan) {
            (Ok(read), Some(Plan::Keyset(k))) if !cancel && read.complete && read.rows == k.chunk => Some(
                read.last.as_deref().and_then(|last| k.after(last)).filter(|sql| j.last_chunk.as_ref() != Some(sql)),
            ),
            _ => None,
        };
        let msg = match (next, result) {
            (Some(Some(sql)), _) => {
                j.last_chunk = Some(sql.clone());
                return self.tables_send(sql, ExportGuard::Keyset);
            }
            (Some(None), _) => Ctl::Fail(Failure::Key),
            _ if cancel || cancelled => Ctl::Cancel,
            (None, Ok(read)) if read.complete => Ctl::Finish,
            // The writer stopped reading (it failed): it says why itself.
            (None, Ok(_)) => {
                j.step = Step::Ending;
                return;
            }
            (None, Err(e)) => Ctl::Fail(Failure::Db(e)),
        };
        j.step = Step::Ending;
        if let Some(w) = &j.writer {
            let _ = w.ctl.send(msg);
        }
    }

    /// News of a table's writer.
    fn tables_writer_news(&mut self, writer: u64, news: ExportNews) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        if j.writer.as_ref().is_none_or(|w| w.id != writer) {
            return;
        }
        let Some(c) = j.current else { return };
        match news {
            ExportNews::Ready { .. } => {
                if j.step != Step::Preflight {
                    return;
                }
                if j.stop.is_some() {
                    // Told to stop while the file opened: it stops (it may have the word already).
                    j.step = Step::Ending;
                    return;
                }
                let first = match &j.plan {
                    Some(Plan::Keyset(k)) => (k.first(), ExportGuard::Keyset),
                    Some(Plan::Stream { sql, guard }) => (sql.clone(), *guard),
                    Some(Plan::Local) | None => return,
                };
                self.tables_send(first.0, first.1);
            }
            ExportNews::Progress { rows, bytes } => {
                j.tables[c].state = TableState::Running { rows, bytes };
                if let Some(m) = self.tables_export_status() {
                    self.show_status(Notice::new(m, Level::Info));
                }
            }
            ExportNews::Columns(cols) => self.tables_columns_came(cols),
            ExportNews::Finishing { rows } => {
                if let Some(w) = j.writer.as_mut() {
                    w.finishing = true;
                }
                if let TableState::Running { rows: r, .. } = &mut j.tables[c].state {
                    *r = rows;
                }
            }
            ExportNews::Ended(outcome) => {
                if let Some(w) = j.writer.take() {
                    self.keep_writer(w.thread);
                }
                self.tables_outcome(outcome);
            }
        }
    }

    /// The current table's writer ended: its outcome, then the next table or the end.
    fn tables_outcome(&mut self, outcome: Outcome) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        let Some(c) = j.current else { return };
        j.step = Step::Idle;
        match outcome {
            Outcome::Done { rows, bytes, path, .. } => j.tables[c].state = TableState::Done { rows, bytes, path },
            Outcome::Cancelled { rows, partial } => {
                j.stop.get_or_insert(Stop::Cancel);
                j.tables[c].state = TableState::Cancelled { rows, partial };
            }
            Outcome::Dropped { rows, .. } => {
                j.stop.get_or_insert(Stop::Cancel);
                j.tables[c].state = TableState::Cancelled { rows, partial: None };
            }
            Outcome::Failed { why, rows, partial } => {
                let stop = stops(&why);
                return self.tables_failed_after(why, rows, partial, stop);
            }
            // A file is in the way that the user did not agree to replace.
            Outcome::Exists { path, .. } => {
                return self.tables_failed_after(Failure::TargetAppeared(path), 0, None, true);
            }
        }
        self.tables_next();
    }

    /// The current table failed before its writer started (`stop`: the job stops too).
    fn tables_table_failed(&mut self, why: Failure, stop: bool) {
        self.tables_failed_after(why, 0, None, stop);
    }

    /// The current table failed, `reason` in words, before its writer started.
    fn tables_table_failed_with(&mut self, reason: String, stop: bool) {
        if let Some(j) = self.exports.tables.as_mut()
            && let Some(c) = j.current
        {
            j.tables[c].state = TableState::Failed { reason, rows: 0, partial: None };
            if stop {
                j.stop.get_or_insert(Stop::Fatal);
            }
        }
        self.tables_next();
    }

    /// The current table failed with `why` after `rows` rows (kept in `partial`).
    fn tables_failed_after(&mut self, why: Failure, rows: u64, partial: Option<PathBuf>, stop: bool) {
        let reason = self.tables_reason(&why);
        if let Some(j) = self.exports.tables.as_mut()
            && let Some(c) = j.current
        {
            j.tables[c].state = TableState::Failed { reason, rows, partial };
            if stop {
                j.stop.get_or_insert(Stop::Fatal);
            }
        }
        self.tables_next();
    }

    /// The current table failed with `why` (the job stops already).
    fn tables_failed(&mut self, why: Failure, rows: u64, partial: Option<PathBuf>) {
        self.tables_failed_after(why, rows, partial, true);
    }

    /// Why a table of the explorer's export failed, in words.
    fn tables_reason(&self, why: &Failure) -> String {
        match why {
            Failure::Db(DbError::LockTimeout(_) | DbError::LockBusy(_) | DbError::ServerLockTimeout(_)) => {
                self.i18n.label(Label::ExportWhyBusy).to_string()
            }
            Failure::SessionEnded => self.i18n.label(Label::ExportWhyJobSessionEnded).to_string(),
            why => self.export_failure_text(why),
        }
    }

    /// The job's session ended (`why`): the job stops; the current table ends with it (its writer
    /// told, when it has one).
    fn tables_fatal(&mut self, why: Failure) {
        let Some(j) = self.exports.tables.as_mut() else { return };
        if j.ended.is_some() {
            return;
        }
        j.stop.get_or_insert(Stop::Fatal);
        if let Some(w) = &j.writer {
            // Its writer ends the table with it.
            let _ = w.ctl.send(Ctl::Fail(why));
            j.step = Step::Ending;
            return;
        }
        match j.step {
            // Before its folder was made: the first table fails with it.
            Step::Folder => {
                j.current = Some(0);
                self.tables_failed(why, 0, None);
            }
            Step::Structure(_) | Step::Columns => self.tables_failed(why, 0, None),
            Step::Preflight | Step::Reading | Step::Ending | Step::Idle => self.tables_end(),
        }
    }

    /// Stop the explorer's export (the user's cancel, a disconnect, a quit): the table being
    /// written ends as a tab's cancelled export does (its partial file kept when it holds rows),
    /// the rest are not exported. Whether one ran.
    pub fn stop_tables_export(&mut self) -> bool {
        let Some(j) = self.exports.tables.as_mut().filter(|j| j.ended.is_none()) else { return false };
        j.stop = Some(Stop::Cancel);
        match j.step {
            Step::Preflight | Step::Reading => {
                if let Some(w) = &j.writer {
                    let _ = w.ctl.send(if w.finishing { Ctl::Drop } else { Ctl::Cancel });
                }
                if j.step == Step::Reading
                    && let Some(s) = &j.session
                {
                    s.cancel();
                }
                j.step = Step::Ending;
            }
            // Its writer ends by itself, unless it is finishing a file: that is dropped, as a tab
            // export's is.
            Step::Ending => {
                if let Some(w) = j.writer.as_ref().filter(|w| w.finishing) {
                    let _ = w.ctl.send(Ctl::Drop);
                }
            }
            Step::Structure(_) | Step::Columns => {
                if let Some(c) = j.current {
                    j.tables[c].state = TableState::Cancelled { rows: 0, partial: None };
                }
                self.tables_end();
            }
            Step::Folder | Step::Idle => self.tables_end(),
        }
        true
    }

    /// Profile `id`'s sessions close (a disconnect, a reconnect, a delete): the explorer's
    /// export on it ends with its session.
    pub(in crate::app) fn tables_session_closed(&mut self, id: ProfileId) {
        if !self.tables_exporting_on(id) {
            return;
        }
        let Some(j) = self.exports.tables.as_mut() else { return };
        if let Some(s) = j.session.take() {
            s.close();
        }
        j.generation = self.tabs.next_generation();
        self.tables_fatal(Failure::SessionEnded);
    }

    /// A table waiting for its structure whose metadata session went (its answer will not
    /// come): it goes on without it.
    pub(in crate::app) fn sweep_tables_export(&mut self) {
        let Some(j) = self.exports.tables.as_ref().filter(|j| j.ended.is_none()) else { return };
        let gone = match &j.step {
            Step::Structure(Via::Meta(g)) => {
                self.conns.get(j.profile).is_none_or(|c| c.meta.is_none() || c.generation != *g)
            }
            Step::Structure(Via::Aux(id)) => {
                let db = j.database.as_deref().unwrap_or_default();
                self.conns.aux(j.profile, db).is_none_or(|a| a.id != *id || a.session.is_none())
            }
            _ => false,
        };
        if gone {
            self.tables_columns();
        }
    }

    /// The job ends: its one terminal event. The tables not reached are not exported, its
    /// session closes, and the status bar says how it went.
    fn tables_end(&mut self) {
        let now = self.now();
        let generation = self.tabs.next_generation();
        let Some(j) = self.exports.tables.as_mut().filter(|j| j.ended.is_none()) else { return };
        j.ended = Some(now);
        j.step = Step::Idle;
        for t in j.tables.iter_mut().filter(|t| matches!(t.state, TableState::Waiting | TableState::Running { .. })) {
            t.state = TableState::NotRun;
        }
        if let Some(s) = j.session.take() {
            s.close();
        }
        // A late word of its session is dropped.
        j.generation = generation;
        let writer = j.writer.take();
        let (count, failed, skipped) = j.counts();
        if let Some(w) = writer {
            let _ = w.ctl.send(Ctl::Cancel);
            self.keep_writer(w.thread);
        }
        let level = if failed + skipped == 0 { Level::Success } else { Level::Warning };
        let m = Notice::new(
            Msg::ExportTablesEnded { count, failed: failed.to_string(), skipped: skipped.to_string() },
            level,
        );
        self.show_status(m.clone());
        self.tables_ended_hidden(&m);
        self.flash(m);
    }

    /// What the status bar says while the explorer's export runs: the table, its place, rows.
    pub fn tables_export_status(&self) -> Option<Msg> {
        let j = self.exports.tables.as_ref()?;
        let c = j.current()?;
        let rows = match &j.tables[c].state {
            TableState::Running { rows, .. } => *rows,
            _ => 0,
        };
        Some(Msg::ExportTablesProgress {
            count: rows,
            index: (c + 1).to_string(),
            total: j.tables.len().to_string(),
            table: j.tables[c].name.clone(),
        })
    }

    /// Quitting: the explorer's export stops (its writer ends its file; the caller waits for it)
    /// and its session closes.
    pub(in crate::app) fn end_tables_export_for_quit(&mut self) -> Option<std::thread::JoinHandle<()>> {
        let j = self.exports.tables.as_mut()?;
        if let Some(s) = j.session.take() {
            s.close();
        }
        let w = j.writer.take()?;
        let _ = w.ctl.send(Ctl::Cancel);
        let _ = w.ctl.send(Ctl::Drop);
        w.thread
    }
}

/// A table, as opposed to a view: read by its key when it has one that fits.
fn table_like(kind: &TableKind) -> bool {
    matches!(kind, TableKind::Table | TableKind::Partitioned | TableKind::PartOf(_))
}
