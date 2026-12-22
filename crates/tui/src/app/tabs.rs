//! Workspace tabs: each tab has its own editor, results and
//! query session. [`TabManager`] keeps them in order, knows the active one and hands out ids.

use super::{Focus, Notice, Paging, Popup, Results, Running};
use crate::widgets::editor::Editor;
use crate::widgets::grid::GridState;
use datarig_core::driver::{Session, SessionContext};
use datarig_core::profile::ProfileId;
use datarig_core::relations::{Node, Stub};
use datarig_core::sql::dialect::Dialect;
use datarig_core::sql::risk::Classifier;
use datarig_core::textfile::path::FileId;
use datarig_core::textfile::{Format, Seen};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

/// Closed tabs `Space t u` can bring back from memory, newest last (20). Closed
/// consoles are also in the trash of the state directory, where `Space t u` finds them once
/// this list is used up, across restarts too.
pub const REOPEN_LIMIT: usize = 20;

/// Stable id of a tab for the life of the process (never reused).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabKind {
    /// A scratch SQL console (its text is kept in the state directory).
    Console,
    /// A saved query (a file in the data directory).
    Script,
    /// A table or view opened from the explorer: its query is the document,
    /// the results take the whole tab, and there is no editor to show.
    Table,
    /// An object's DDL, read from the catalog: a read-only editor takes the whole tab, and
    /// there are no results.
    Ddl,
    /// The server monitor of a profile (one per profile): its views take the whole tab; no
    /// editor, no results.
    Monitor,
    /// The links of a starting table, from the keys its profile read: its view takes the whole
    /// tab; no editor, no results.
    Relations,
    /// A `.sql` file from anywhere on disk ([`Doc::file`]): written only when asked; its text
    /// that is not in the file yet is kept in the state directory meanwhile.
    File,
}

/// What a DDL tab shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DdlState {
    /// Not read since the tab was restored or brought back: nothing is sent until the user
    /// asks (`r`, the run key).
    NotLoaded,
    /// Waiting for its profile to connect.
    Connecting,
    /// Asked for, not answered yet.
    Loading,
    /// Read: the editor has it.
    Loaded,
    /// Another session's lock was in the way: nothing was read (never a part of the DDL).
    Locked,
    /// Why it could not be read.
    Failed(String),
}

/// A DDL tab's object and where its reading is.
#[derive(Clone, Debug)]
pub struct DdlTab {
    pub object: datarig_core::driver::ddl::DdlObject,
    pub state: DdlState,
    /// The request whose answer the tab waits for: answers to any other one are stale.
    pub request: Option<u64>,
    /// The object as the catalog named it, once read (a name the user typed may differ).
    pub name: Option<String>,
    /// The database the text was read for, once read: the server's own text (MySQL's) runs as
    /// written there. `None`: the tab's own.
    pub database: Option<String>,
    /// The dialect the server's own text is written in, once read (`None`: not known, or a text
    /// rebuilt from the catalog, written for the tab's own dialect).
    pub written_in: Option<datarig_core::sql::dialect::Dialect>,
}

impl DdlTab {
    /// `object`, not read yet.
    pub fn new(object: datarig_core::driver::ddl::DdlObject) -> Self {
        Self { object, state: DdlState::NotLoaded, request: None, name: None, database: None, written_in: None }
    }

    /// Its name: as the catalog named it once read, else its object's.
    pub fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.object.label())
    }
}

/// A Relations tab's starting table and the starts it went through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationsTab {
    pub start: TableRef,
    /// Earlier starts, the latest last (`Backspace`, `[`).
    pub back: Vec<TableRef>,
    /// Starts gone back from, the nearest last (`]`).
    pub forward: Vec<TableRef>,
    /// The selected line of the starting table's links, while they are shown as a list.
    pub cursor: usize,
    /// Its keys are to be read once its profile connects (its database's own session opened).
    pub read_on_connect: bool,
    /// The columns the cards show (`c`).
    pub density: super::relations::layout::Density,
    /// The focused card's table or stub (`None`: the starting table's card).
    pub focus: Option<datarig_core::relations::Node>,
    /// The cell of the view at the top left of the screen.
    pub pan: usize,
    pub scroll: usize,
    /// The wheel or `<` `>` moved the view: it stops following the focus until the focus moves.
    pub detached: bool,
    /// The lines of the view on screen, and where each card was drawn (the pointer finds it),
    /// as last drawn.
    pub page: usize,
    pub hits: Vec<(ratatui::layout::Rect, usize)>,
    /// The last search (`/`) and the hit it started at (`n`, `N` go on from it).
    pub search: Option<(String, usize)>,
    /// The dash along the lit lines as last drawn (`None`: no lit line drawn).
    pub flow: Option<super::relations::flow::Flow>,
    /// The screen cells of the lines as last drawn, each with the lines through it: an index
    /// into `line_sets`.
    pub line_hits: std::collections::HashMap<(u16, u16), usize>,
    /// The same for the cells of the counts beside the cards (drawn over the lines): the lines
    /// each counts.
    pub count_hits: std::collections::HashMap<(u16, u16), usize>,
    /// The sets of lines on screen in the last frame, each its routes in order, the sets in
    /// order.
    pub line_sets: Vec<Vec<usize>>,
    /// Each card's table or stub as last drawn, by index (the starting table's first): a card
    /// under the pointer is the same card in the next frame only while both are the same.
    pub cards: Vec<(Node, Option<Stub>)>,
    /// The tab whose editor opened it: `q` goes back to that editor while the tab is open.
    pub from: Option<TabId>,
}

impl RelationsTab {
    /// From `start`, with no earlier starts.
    pub fn new(start: TableRef) -> Self {
        Self {
            start,
            back: Vec::new(),
            forward: Vec::new(),
            cursor: 0,
            read_on_connect: false,
            density: Default::default(),
            focus: None,
            pan: 0,
            scroll: 0,
            detached: false,
            page: 0,
            hits: Vec::new(),
            search: None,
            flow: None,
            line_hits: Default::default(),
            count_hits: Default::default(),
            line_sets: Vec::new(),
            cards: Vec::new(),
            from: None,
        }
    }

    /// A new start: the view goes back to its top left, the focus to the starting card.
    pub fn restart(&mut self) {
        self.cursor = 0;
        self.focus = None;
        (self.pan, self.scroll, self.detached) = (0, 0, false);
    }
}

/// The table or view a table tab shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRef {
    pub schema: String,
    pub name: String,
}

impl TableRef {
    /// `schema.name`, as the tab label shows it.
    pub fn label(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// The query that reads it in dialect `d`: every column and row, identifiers quoted.
    pub fn query(&self, d: Dialect) -> String {
        format!("SELECT * FROM {}.{}", d.force_quote_ident(&self.schema), d.force_quote_ident(&self.name))
    }

    /// The query that reads it in `lang`: SQL `SELECT *` for SQL engines, or a JSON `find`
    /// command for MongoDB.
    pub fn query_in(&self, lang: datarig_core::sql::dialect::Language) -> String {
        match lang {
            datarig_core::sql::dialect::Language::Sql(d) => self.query(d),
            datarig_core::sql::dialect::Language::Mongo => {
                let coll = serde_json::to_string(&self.name).unwrap_or_else(|_| format!("\"{}\"", self.name));
                format!("{{\"find\": {coll}, \"limit\": 50}}")
            }
        }
    }
}

/// How a tab lays out its panes: a query tab's results pane below the editor (its share of the
/// height, hidden or shown), and the pane zoomed to the whole workspace, if any. Kept per tab;
/// in `workspace.toml` all but a zoom of another pane than the results (`maximized`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneLayout {
    /// Percent of the editor and results area the results take ([`PaneLayout::MIN`] to
    /// [`PaneLayout::MAX`]).
    pub share: u16,
    /// The user hid the pane; the next run shows it again.
    pub hidden: bool,
    /// The pane zoomed to the whole workspace (tmux style; the others are not drawn), or none.
    /// `Results` is the results pane with its inspector, and also the results' "maximise".
    pub zoom: Option<Focus>,
}

impl PaneLayout {
    pub const DEFAULT_SHARE: u16 = datarig_core::workspace::DEFAULT_SHARE;
    pub const MIN: u16 = 20;
    pub const MAX: u16 = 80;
    /// One key press grows or shrinks the pane by this much.
    pub const STEP: u16 = 5;

    /// `share` within the limits.
    pub fn clamped(share: u16) -> u16 {
        share.clamp(Self::MIN, Self::MAX)
    }
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self { share: Self::DEFAULT_SHARE, hidden: false, zoom: None }
    }
}

/// Where the tab's query session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// No session.
    Idle,
    /// Opened, `Connected` not reported yet (statements sent now wait for it).
    Opening,
    /// Connected.
    Ready,
    /// The connection ended by itself. The next run opens a new session.
    Lost,
}

/// Which row result of a run: result set `set` of statement `statement` (0: the statement's
/// first, its own result; a later one is a SQL Server batch's, only read). Ordered as the run
/// went: by statement, then set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResultKey {
    pub statement: usize,
    pub set: u32,
}

impl ResultKey {
    /// The first result set of statement `statement`.
    pub fn first(statement: usize) -> Self {
        Self { statement, set: 0 }
    }
}

/// A row result that is not the one shown, with its own place in the grid.
pub struct Parked {
    pub rs: crate::widgets::grid::ResultSet,
    pub grid: GridState,
}

/// What a query tab's results pane shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultView {
    /// The tab's `results`: a row result (one of the result tabs), or what the last run said.
    #[default]
    Rows,
    /// Every statement of the last run and what it did, and the app's notes about it.
    Messages,
    /// The plan of a statement of the run (`TabSession::plan`).
    Plan,
    /// The shown row result as a chart (`TabSession::chart`).
    Chart,
    /// The pending changes of the shown row result, while it has some.
    Changes,
}

/// The tab's query session and what runs on it.
pub struct TabSession {
    pub session: Option<Session>,
    /// Generation of `session`: events of an older one are dropped.
    pub generation: u64,
    pub state: SessionState,
    pub running: Option<Running>,
    /// The server reports an open transaction on this session.
    pub tx_open: bool,
    /// That transaction is aborted: only `ROLLBACK` works until it ends.
    pub tx_aborted: bool,
    /// The user's own transaction block is open (`DbEvent::Block`): `tx_open` also counts the
    /// transaction that holds a result's portal.
    pub in_block: bool,
    /// Id of the last statement run here (results of other ids are stale).
    pub query_id: u64,
    /// The running statements change the schema (DDL): the profile's key cache is read again
    /// once they end (after the transaction ends, when they ran inside one).
    pub ddl: bool,
    /// DDL ran inside the open transaction: the key cache is read again when it ends.
    pub ddl_in_tx: bool,
    /// A transaction was open when the connection was lost (said once it reconnects).
    pub lost_tx: bool,
    /// When the tab's session was last used (a run, an answer of its), by the app's clock and
    /// the wall clock: idle since ([`super::idle`]).
    pub used: Option<(std::time::Instant, std::time::SystemTime)>,
    /// The tab was warned that its idle session closes soon with its open transaction (once
    /// per idle period).
    pub idle_warned: bool,
    /// The lock wait limit the tab's session was opened with: the environment's, or what its
    /// start-up statements set in its place (`None`: the server's, or one the app does not know).
    pub lock_wait: Option<std::time::Duration>,
    /// The server's idle limit the tab's start-up statements set in place of the environment's
    /// `idle_disconnect` when its session was opened (`None`: none sets it).
    pub idle: Option<datarig_core::profile::session::IdleOverride>,
    /// The session's start-up statements go in each transaction instead (a pooler:
    /// `DbEvent::SessionPerTransaction`), so those with no such form were not sent.
    pub session_pooled: bool,
    /// Whether the result's portal is open, and since when nobody fetched from it.
    pub paging: Paging,
    /// The statements of the last run and what each one did.
    pub run: super::runlog::RunLog,
    /// The row results of the run they came from that are not shown now, by statement and
    /// result set in that run (one result tab each). The shown one is the tab's
    /// `results`. Each has its own store, which spills like the result's; past its limit the
    /// rest of a result's rows are read and dropped.
    pub steps: std::collections::BTreeMap<ResultKey, Parked>,
    /// The result whose rows the tab's `results` holds, when it holds rows.
    pub shown: Option<ResultKey>,
    /// What the results pane shows: a row result (the tab's `results`) or the Messages of the
    /// last run.
    pub view: ResultView,
    /// The run the row results came from, when a later run did not replace them (it returned
    /// no rows): its statements name the result tabs, which say they are from an earlier run.
    pub kept_log: Option<super::runlog::RunLog>,
    /// The running run has not delivered a row result yet: its first one replaces the row
    /// results of the run before.
    pub replace_pending: bool,
    /// The first line of the Messages list on screen.
    pub messages_scroll: usize,
    /// The plan a statement of the row results' run returned (`EXPLAIN (FORMAT JSON)`), and
    /// how it is shown. It goes with those row results.
    pub plan: Option<super::plan::PlanTab>,
    /// The chart of the shown row result and what it draws, once asked for: it follows the
    /// result shown (a later run's too, keeping the columns chosen while they are there).
    pub chart: Option<super::chart::ChartTab>,
    /// Where the run's last statement's result came from: paging past its
    /// closed portal and counting happen only on that profile, binding and session.
    pub origin: Option<super::pages::Origin>,
    /// The statement is being run again to fetch past its closed portal.
    pub resuming: Option<super::pages::Resuming>,
    /// The page to show once the page being fetched arrives.
    pub want_page: Option<usize>,
    /// The driver said the coming first page of the running query is not held
    /// (`DbEvent::Released`): with more rows after it, its paging is `Paging::Released`.
    pub released: bool,
    /// The storage classes the driver said of the values of the coming page of run `.0`
    /// (`DbEvent::Classes`, sent right before it), taken by that page.
    pub classes: Option<(u64, datarig_core::driver::StorageClasses)>,
    /// The statement whose rows are being counted.
    pub count_for: Option<usize>,
    /// How many of the user's transactions began in this tab (the open one's number).
    pub tx_epoch: u64,
    /// An Apply the server confirmed wrote in the user's transaction with this number: its
    /// commit marks the other tabs of the table, also once the rows the Apply changed are gone.
    pub applied_in_tx: Option<u64>,
    /// The result's statement may be run again for the next page past its closed portal (the
    /// plain-`SELECT` allowlist), as found when the portal closed.
    pub rerun_ok: bool,
    /// `session` was opened read-only (its profile's policy was read-only then).
    pub read_only: bool,
    /// The running statements include an `EXPLAIN ANALYZE` of more than a read: the driver
    /// rolls back what it ran, and the tab says so when the run ends well.
    pub explain_rolled_back: bool,
    /// The risk classifier of the tab's language, with the statements `session` prepared
    /// (`PREPARE`), as far as the server confirmed it, and what each one does: an `EXECUTE` is
    /// checked as the statement it runs. A new session starts with none; a new language gets a
    /// new classifier.
    pub prepared: Classifier,
    /// The statements of the running run the server has not answered yet, with their place in
    /// it. Sent is not succeeded: what one prepares, deallocates or discards changes `prepared`
    /// only once the server says it succeeded; when it failed, was cancelled or never ran
    /// (the run stopped before it, the connection was lost), every name it may have touched
    /// is forgotten, so an `EXECUTE` of it asks.
    pub unconfirmed: Vec<(usize, String)>,
    /// Where `session` works, as the server said once it connected: its database
    /// and the schemas of its search path that exist.
    pub context: Option<(String, Vec<String>)>,
    /// `session` sets the tab's search path in each transaction (it was not applied at
    /// connect, a pooler: `DbEvent::ContextPerTransaction`).
    pub path_per_transaction: bool,
    /// The language `session` said its text is read in (`DbEvent::Language`: a MySQL session's
    /// sql mode); `None` until it says, and for a driver whose sessions do not.
    pub language: Option<datarig_core::sql::dialect::Language>,
    /// What `session` found its server to be (`DbEvent::Server`), with the generation of the
    /// session that said it: only that session's ([`TabSession::current_facts`]).
    pub facts: Option<(u64, std::sync::Arc<datarig_core::engine::ServerFacts>)>,
    /// A run that waits for `session` to connect, as only that session's word decides how it is
    /// judged ([`super::App::waits_for_session`]): judged and sent once it has.
    pub held: Option<super::conn::Queued>,
    /// What `session`'s values are read in (`DbEvent::SessionValues`: a MySQL session's time
    /// zone and results character set); `None` until it says, and for a driver whose sessions
    /// do not.
    pub values: Option<datarig_core::driver::SessionValues>,
    /// Whether `session`'s settings that change how its values are shown are those a session
    /// opens with (`DbEvent::ValuesAsOpened`: a SQL Server session's `TEXTSIZE`); `None` until
    /// it says, and for a driver whose sessions do not.
    pub as_opened: Option<bool>,
    /// How `session` writes dates, times and intervals as text (`DbEvent::TextStyle`: a
    /// PostgreSQL session's `DateStyle`, `IntervalStyle` and `TimeZone`); `None` until it says,
    /// when it says it does not know, and for a driver whose sessions do not.
    pub text: Option<datarig_core::driver::TextStyle>,
    /// What the statement running now does to the values its result is read in, as its session
    /// said (run `query_id`): server code runs (`DbEvent::ValuesNotKnown`, its next result is
    /// read in values not known), the values changed while it ran (`DbEvent::SessionValues`
    /// before it answered), and which statement of the run it is (`DbEvent::Started`).
    pub reading: Reading,
    /// The transaction block open on `session` (`DbEvent::Block`), when it began and what it
    /// did, as far as the app follows it.
    pub tx: Option<super::tx::OpenTx>,
    /// An Apply left the transaction it ran in open for manual commit (its number), before
    /// that transaction's block was reported: it goes into `tx` once the block begins.
    pub apply_tx: Option<(u64, super::tx::TxEntry, u64)>,
    /// `DbEvent::ManualBegun` of run `.0` at statement `.1`: the block that follows is one the
    /// session opened for manual commit.
    pub manual_begun: Option<(u64, usize)>,
    /// From which statement of the last run the statements ran in `tx` (none: no block was
    /// open while it ran).
    pub tx_from: Option<usize>,
    /// The id the run in `run` was sent with (`DbCommand::Execute`).
    pub run_id: u64,
    /// The statements of run `.0` before `.1` are in `tx`'s log already (or never go there).
    pub booked: (u64, usize),
    /// How the block that ends next ended, when the app knows it from what came before (its
    /// `EndTx` answer, the server ending it).
    pub closing: Option<TxEnd>,
    /// A commit or a rollback asked for (`DbCommand::EndTx`) that has not been answered.
    pub ending: Option<super::tx::Ending>,
    /// How the last one asked for ended: as asked (`true`: committed, rolled back), or not (a
    /// failure, a rollback instead of a commit).
    pub last_end: Option<bool>,
    /// The session runs without autocommit (the user's `SET autocommit = 0`, MySQL:
    /// `DbEvent::Autocommit`).
    pub autocommit_off: bool,
    /// The isolation level the session's next transaction runs in, as its driver reports it
    /// (MySQL: `DbEvent::Isolation`); `None`: not known.
    pub isolation: Option<datarig_core::driver::Isolation>,
    /// Goes up whenever what decides whether a read locks rows may have changed: the session,
    /// its level, its autocommit, a transaction's start or end. Never goes back, so a state that
    /// comes back to earlier values is never the earlier one.
    pub safety_rev: u64,
    /// The last run went to the session with `TxRule::Manual`.
    pub sent_manual: bool,
    /// A procedure that commits by itself failed as the first statement of a transaction
    /// opened for it: the statement, to offer running it outside a transaction once that
    /// transaction is rolled back.
    pub outside_offer: Option<String>,
    /// Which server session `session` is, as far as it said (a Monitor tab of the profile marks
    /// that session's row as this tab's): asked once per session, never kept past it.
    pub own: OwnAsk,
}

/// What a query session said of the server session it is ([`TabSession::own`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OwnAsk {
    /// Not asked on this session.
    #[default]
    NotAsked,
    /// Asked (`DbCommand::ServerSession`), with this request; not answered yet.
    Asked(u64),
    /// Its answer, the id shown for display only with an answer not known (the monitor marks
    /// the tab's row by it, nothing else reads it), and when it came (an answer that tells
    /// nothing and shows no id is asked again later).
    Known(datarig_core::driver::OwnSession, Option<i64>, std::time::Instant),
}

/// See [`TabSession::reading`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    /// The run whose statement it is.
    pub query: u64,
    /// The statement of a run of several (`Started`); `None` for the run's one statement.
    pub step: Option<usize>,
    pub not_known: bool,
    pub moved: bool,
    /// The run's answer (its last statement's result) came in this run.
    pub answer: bool,
}

impl TabSession {
    /// What the tab's session that is open now found its server to be; `None` before it says,
    /// without a session, and for the facts of a session that ended (another generation).
    pub fn current_facts(&self) -> Option<&std::sync::Arc<datarig_core::engine::ServerFacts>> {
        match &self.facts {
            Some((generation, facts)) if *generation == self.generation && self.session.is_some() => Some(facts),
            Some(_) | None => None,
        }
    }

    fn new() -> Self {
        Self {
            session: None,
            generation: 0,
            state: SessionState::Idle,
            running: None,
            tx_open: false,
            tx_aborted: false,
            in_block: false,
            query_id: 0,
            ddl: false,
            ddl_in_tx: false,
            lost_tx: false,
            used: None,
            idle_warned: false,
            lock_wait: None,
            idle: None,
            session_pooled: false,
            paging: Paging::None,
            run: super::runlog::RunLog::default(),
            steps: std::collections::BTreeMap::new(),
            shown: None,
            view: ResultView::Rows,
            kept_log: None,
            replace_pending: false,
            messages_scroll: 0,
            plan: None,
            chart: None,
            origin: None,
            resuming: None,
            want_page: None,
            released: false,
            classes: None,
            count_for: None,
            tx_epoch: 0,
            applied_in_tx: None,
            rerun_ok: false,
            read_only: false,
            explain_rolled_back: false,
            prepared: Classifier::default(),
            unconfirmed: Vec::new(),
            context: None,
            path_per_transaction: false,
            language: None,
            facts: None,
            held: None,
            values: None,
            as_opened: None,
            text: None,
            reading: Reading::default(),
            tx: None,
            apply_tx: None,
            manual_begun: None,
            tx_from: None,
            run_id: 0,
            booked: (0, 0),
            closing: None,
            ending: None,
            last_end: None,
            autocommit_off: false,
            isolation: None,
            safety_rev: 0,
            sent_manual: false,
            outside_offer: None,
            own: OwnAsk::NotAsked,
        }
    }

    /// The user's own transaction block is open: what the tab bar's `◆` and the
    /// status bar's "TX open" show. The transaction the driver opens to hold a result's portal
    /// outside the block is not the user's; it shows as connected.
    pub fn user_tx(&self) -> bool {
        self.tx_open && self.in_block
    }

    /// Ending the session now would roll back something the user may want: the
    /// user's block, or the transaction that holds a result's portal when its statement may
    /// have written (anything but a plain `SELECT` the app could run again: an
    /// `INSERT … RETURNING` whose rows page, a function of the user's). Closing the portal of a
    /// plain read loses nothing. What the confirmations and notices of a rollback ask about.
    pub fn tx_at_risk(&self) -> bool {
        self.user_tx()
            || (self.tx_open && self.run.statements.last().is_none_or(|s| self.prepared.repeatable(&s.sql).is_err()))
    }

    /// The server says the running run's statements up to `index` (all of them: `None`)
    /// succeeded: what they prepared and deallocated counts now.
    pub(super) fn succeeded(&mut self, index: Option<usize>) {
        let n = self.unconfirmed.iter().take_while(|(i, _)| index.is_none_or(|last| *i <= last)).count();
        for (_, sql) in self.unconfirmed.drain(..n) {
            self.prepared.classify(&sql);
        }
    }

    /// The running run ended without the server saying its other statements succeeded: the
    /// names they may have touched are unknown now.
    pub(super) fn unsure(&mut self) {
        for (_, sql) in std::mem::take(&mut self.unconfirmed) {
            self.prepared.forget(&sql);
        }
    }
}

/// Where completion in a string literal waits for a table's structure (its checks' values): the
/// tab's binding and its profile's attempt, the database (`None`: the profile's own) and table,
/// and where the literal's value starts. A structure that comes when any of these changed, or
/// the cursor left the literal, makes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValuesWait {
    pub binding: u64,
    pub profile: ProfileId,
    pub generation: u64,
    pub database: Option<String>,
    pub schema: String,
    pub table: String,
    pub literal: usize,
    /// The text the literal is in (offsets are in it).
    pub owner: crate::app::PopupOwner,
    /// The user asked for the completion (`Ctrl+Space`): the list the values bring is asked
    /// for too.
    pub asked: bool,
}

/// How the user's transaction ended, as far as the app can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxEnd {
    Committed,
    RolledBack,
    /// It ended, and the app cannot tell how (a `PREPARE TRANSACTION`, a procedure that ended
    /// it, a commit whose answer never came).
    Unknown,
}

pub struct Tab {
    pub id: TabId,
    pub kind: TabKind,
    /// The connection profile the tab runs on.
    pub profile: Option<ProfileId>,
    /// The database and schema of the profile's server the tab works in (the
    /// profile's defaults unless chosen). Part of the binding: changing it is a rebind.
    pub context: SessionContext,
    /// Tab generation: a new value each time the tab is (re)bound to a profile. A statement
    /// queued for the tab's connection runs only if the tab still has the binding it was
    /// queued under.
    pub binding: u64,
    pub editor: Editor,
    /// Auto-completion popup of the editor.
    pub popup: Option<Popup>,
    /// When the debounced auto-completion pops up.
    pub completion_due: Option<Instant>,
    /// Completion in a string literal asked for a table's structure for the values its checks
    /// allow: when it comes, the popup is made again if the tab is still where it asked.
    pub values_wait: Option<ValuesWait>,
    pub results: Results,
    pub grid: GridState,
    /// The search of the grid (`/`, `?`, `n`, `N`).
    pub find: super::grid_search::GridFind,
    /// The cell editor, while it is open over a cell of the shown result.
    pub cell_edit: Option<super::edit::CellEdit>,
    /// The peek at the rows a key of the cursor's row links (`K`), while it is open.
    pub peek: Option<Box<super::peek::Peek>>,
    pub exec: TabSession,
    /// The last statement outcome of this tab (the status bar shows it while the tab is active).
    pub status: Option<Notice>,
    /// What became of an Apply's changes as its transaction or session ended: said once the
    /// event is handled (its own outcome would replace it).
    pub edit_said: Option<Notice>,
    /// An Apply's changes reached the table (it committed, or the transaction it ran in did):
    /// the other tabs of the table are marked once the event is handled.
    pub wrote_table: bool,
    /// Where the tab's text is kept.
    pub doc: Doc,
    /// The results pane's place below the editor (a query tab).
    pub pane: PaneLayout,
    /// A statement was run in the tab (since it opened or was restored): a query tab shows its
    /// results pane from then on, unless the user hides it.
    pub ran: bool,
}

/// Where a tab's text is kept, and what is on disk.
pub struct Doc {
    /// The console's file name in the state directory (`consoles/<id>.sql`).
    pub console_id: String,
    /// A saved query: its path in the scripts directory.
    pub script: Option<String>,
    /// The text as last written or read.
    pub saved: String,
    /// The editor's text version when it was last written (the text is `saved` while the
    /// editor still has this version).
    pub saved_version: Option<u64>,
    /// When the oldest edit not written yet was made.
    pub unsaved_since: Option<Instant>,
    /// The text was written (or read) at least once: a new console has no file yet.
    pub written: bool,
    /// The script file's version as last written or read: its stamp and the hash of its bytes
    /// (a save checks it first).
    pub seen: Option<Seen>,
    /// How the script file is written back: its encoding, byte order mark and line endings,
    /// as it was read (a console's text is UTF-8 with LF line breaks).
    pub format: Format,
    /// When the next autosave is due (at most [`crate::app::AUTOSAVE`] after an edit).
    pub save_due: Option<Instant>,
    /// Why the last save failed (the tab shows it is not saved; the next one tries again).
    pub save_error: Option<datarig_i18n::Msg>,
    /// The script changed or went away on disk: nothing is written until the user decides.
    pub conflict: bool,
    /// Restored or opened without connecting: the profile connects once the tab has the focus.
    pub lazy_connect: bool,
    /// Brought back from a console file the saved workspace did not list (the tab bar says
    /// so).
    pub recovered: bool,
    /// The profile the tab was saved with when that profile is not among the profiles (the
    /// config file cannot be read, or no longer lists it): the tab has no connection, but the
    /// binding is written back as it is, so it works again once the profile is back. Only
    /// binding the tab to a profile or deleting that profile in the app drops it.
    pub kept_profile: Option<ProfileId>,
    /// A console's number in its name (`console 3`): the lowest one no other open tab had when
    /// it opened, kept in `workspace.toml` (0: not numbered yet).
    pub console_no: u32,
    /// The table a table tab shows.
    pub table: Option<TableRef>,
    /// A table tab's query: its filter and order, as written, sent and shown (made at its
    /// first run).
    pub table_query: Option<Box<super::table_query::TableQuery>>,
    /// A table tab's own view of its table's columns: what its grid hides, whether it reads
    /// the invisible ones.
    pub columns: super::table_view::TabColumns,
    /// The object a DDL tab shows.
    pub ddl: Option<DdlTab>,
    /// A Monitor tab's connection, reads and views.
    pub monitor: Option<super::monitor::MonitorTab>,
    /// A Relations tab's starting table and walk.
    pub relations: Option<RelationsTab>,
    /// A file tab's file.
    pub file: Option<FileDoc>,
}

/// The file of a file tab ([`TabKind::File`]). Its version last read or written is
/// [`Doc::seen`], its form [`Doc::format`]; [`Doc::saved`] is the text last kept (in the
/// file, or in the copy of the text not saved, `files/<console_id>.sql`).
#[derive(Clone, Debug)]
pub struct FileDoc {
    /// Absolute and UTF-8.
    pub path: PathBuf,
    /// The file itself, however its path is spelt: one tab per file (`None`: not known).
    pub id: Option<FileId>,
    /// The text as last read from the file or written to it (`None`: not known, the file is
    /// gone or could not be read). The tab shows `*` while its text differs.
    pub disk: Option<String>,
    /// No write permission, as last seen: the pane says so, and a save is refused.
    pub read_only: bool,
    /// The text not in the file is in the copy (written, not removed since).
    pub copy: bool,
    /// Whether the text differs from [`FileDoc::disk`], at an editor version (drawn every
    /// frame: the texts are compared once per version).
    pub unsaved_at: Cell<Option<(u64, bool)>>,
}

impl FileDoc {
    /// A file just read (or written) at `path`, with `text`.
    pub fn new(path: PathBuf, text: &str) -> Self {
        let id = FileId::of(&path).ok();
        let read_only = datarig_core::textfile::read_only(&path);
        FileDoc { path, id, disk: Some(text.to_string()), read_only, copy: false, unsaved_at: Cell::new(None) }
    }

    /// The file's name, as tabs and messages name it.
    pub fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

impl Doc {
    fn new() -> Self {
        Self {
            console_id: datarig_core::workspace::new_id(),
            script: None,
            saved: String::new(),
            saved_version: None,
            unsaved_since: None,
            written: false,
            seen: None,
            format: Format::default(),
            save_due: None,
            save_error: None,
            conflict: false,
            lazy_connect: false,
            recovered: false,
            kept_profile: None,
            console_no: 0,
            table: None,
            table_query: None,
            columns: super::table_view::TabColumns::default(),
            ddl: None,
            monitor: None,
            relations: None,
            file: None,
        }
    }
}

impl Tab {
    /// Its session sets the tab's search path in each transaction (a pooler): a
    /// statement of the run that sets `search_path` for the session (`risk::Risk::session_path`,
    /// read from the parse tree) is not blocked, but the run's Messages say once that the tab
    /// ignores it and that it stays on the pooled connection for other clients (the status bar
    /// too when the run ends). An `EXECUTE` is read through the session's prepared
    /// statements, as the run's own `PREPARE`s change them.
    pub fn warn_session_path(&mut self) {
        use super::Level;
        use datarig_i18n::Msg;
        let schema = self.context.schema.clone().unwrap_or_default();
        let warning = Msg::ContextSessionPath { schema };
        if self.exec.run.notes.iter().any(|n| n.msg == warning) {
            return;
        }
        // Only a text that names the setting or `set_config` can set it, and only one that
        // prepares, runs or drops a prepared statement changes what an `EXECUTE` does (a cheap
        // look first).
        const WORDS: [&str; 6] = ["search_path", "set_config", "execute", "prepare", "deallocate", "discard"];
        let may = |sql: &str| {
            let l = sql.to_ascii_lowercase();
            WORDS.iter().any(|w| l.contains(w))
        };
        let mut classifier = self.exec.prepared.clone();
        let sets = self.exec.run.statements.iter().any(|s| may(&s.sql) && classifier.classify(&s.sql).session_path);
        if sets {
            self.exec.run.notes.push(Notice::new(warning, Level::Warning));
        }
    }

    /// The run's warning about a session-level `search_path` ([`Tab::warn_session_path`]), if
    /// it has one: the status bar's message when the run ends.
    pub fn session_path_note(&self) -> Option<Notice> {
        use datarig_i18n::Msg;
        self.exec.run.notes.iter().find(|n| matches!(n.msg, Msg::ContextSessionPath { .. })).cloned()
    }

    pub fn new(id: TabId, kind: TabKind, profile: Option<ProfileId>, editor: Editor) -> Self {
        Self {
            id,
            kind,
            profile,
            context: SessionContext::default(),
            binding: 0,
            editor,
            popup: None,
            completion_due: None,
            values_wait: None,
            results: Results::Empty,
            grid: GridState::default(),
            find: Default::default(),
            cell_edit: None,
            peek: None,
            edit_said: None,
            wrote_table: false,
            exec: TabSession::new(),
            status: None,
            doc: Doc::new(),
            pane: PaneLayout::default(),
            ran: false,
        }
    }

    /// Put `editor` in place of the tab's editor, in the tab's language.
    pub fn replace_editor(&mut self, mut editor: Editor) {
        editor.set_language(self.editor.language());
        self.editor = editor;
    }

    /// A table tab (no editor on screen, the results take the whole tab).
    pub fn is_table(&self) -> bool {
        self.kind == TabKind::Table
    }

    /// A DDL tab (a read-only editor takes the whole tab, no results).
    pub fn is_ddl(&self) -> bool {
        self.kind == TabKind::Ddl
    }

    /// A Monitor tab (its views take the whole tab: no editor, no results).
    pub fn is_monitor(&self) -> bool {
        self.kind == TabKind::Monitor
    }

    /// A Relations tab (its view takes the whole tab: no editor, no results).
    pub fn is_relations(&self) -> bool {
        self.kind == TabKind::Relations
    }

    /// A query tab: a console or a saved query, whose text is the user's (it is saved, it
    /// runs, its connection can change).
    pub fn is_query(&self) -> bool {
        matches!(self.kind, TabKind::Console | TabKind::Script | TabKind::File)
    }

    /// A file tab (a `.sql` file from disk).
    pub fn is_file(&self) -> bool {
        self.kind == TabKind::File
    }

    /// A file tab whose text is not in its file (`*`): edited since it was read or written, or
    /// its file is gone.
    pub fn file_unsaved(&self) -> bool {
        let Some(f) = &self.doc.file else { return false };
        let version = self.editor.version();
        if let Some((v, unsaved)) = f.unsaved_at.get()
            && v == version
        {
            return unsaved;
        }
        let unsaved = f.disk.as_deref() != Some(self.editor.text().as_str());
        f.unsaved_at.set(Some((version, unsaved)));
        unsaved
    }

    /// A statement as it is sent: a file whose every line break is CRLF (edited as LF) sends
    /// its statements with CRLF, the bytes the file holds.
    pub fn as_sent(&self, statement: String) -> String {
        match self.doc.format.line_ending {
            datarig_core::textfile::LineEnding::Crlf => statement.replace('\n', "\r\n"),
            _ => statement,
        }
    }

    /// The run the row results came from: an earlier run when the last one returned none.
    pub fn rows_log(&self) -> &super::runlog::RunLog {
        self.exec.kept_log.as_ref().unwrap_or(&self.exec.run)
    }

    /// The statement whose rows the tab's `results` holds (empty when it holds none): a whole
    /// batch for a later result set of it.
    pub fn shown_sql(&self) -> &str {
        self.exec.shown.and_then(|k| self.rows_log().statements.get(k.statement)).map_or("", |s| s.sql.as_str())
    }

    /// The row results, in their order (the result tabs).
    pub fn result_tabs(&self) -> Vec<ResultKey> {
        let mut v: Vec<ResultKey> = self.exec.steps.keys().copied().collect();
        if let (Some(i), super::Results::Rows(_)) = (self.exec.shown, &self.results) {
            v.push(i);
        }
        v.sort_unstable();
        v
    }

    /// The shown row result has something for the Changes tab: pending changes, changes being
    /// applied or applied, an Apply whose result is not known, applied changes gone.
    pub fn has_changes(&self) -> bool {
        matches!(&self.results, super::Results::Rows(rs) if rs.edit.tab_shows().is_some())
    }

    /// The name result `key` goes by: `Result 3` for statement 3's first result set (the number
    /// Messages gives the statement), `Result 3.2` for its second.
    pub fn result_label(&self, i18n: &datarig_i18n::I18n, key: ResultKey) -> String {
        let n = (key.statement + 1).to_string();
        match key.set {
            0 => i18n.msg(&datarig_i18n::Msg::ResultsTabResult { n }).to_string(),
            set => i18n.msg(&datarig_i18n::Msg::ResultsTabResultSet { n, set: (set + 1).to_string() }).to_string(),
        }
    }

    /// Show row result `i` (the shown one is parked with its grid first).
    pub fn show_result(&mut self, i: ResultKey) {
        self.exec.view = ResultView::Rows;
        if self.exec.shown == Some(i) && matches!(self.results, super::Results::Rows(_)) {
            return;
        }
        let Some(next) = self.exec.steps.remove(&i) else { return };
        self.park_shown();
        self.results = super::Results::Rows(Box::new(next.rs));
        self.grid = next.grid;
        self.exec.shown = Some(i);
    }

    /// Put the shown row result with the others (the tab's `results` then holds none).
    pub fn park_shown(&mut self) {
        if let (Some(j), super::Results::Rows(_)) = (self.exec.shown, &self.results) {
            let super::Results::Rows(rs) = std::mem::replace(&mut self.results, super::Results::Empty) else {
                return;
            };
            let grid = std::mem::take(&mut self.grid);
            self.exec.steps.insert(j, Parked { rs: *rs, grid });
        }
        self.exec.shown = None;
    }

    /// The row results of the run before go (the running run delivered its first rows).
    pub fn drop_rows(&mut self) {
        self.exec.steps.clear();
        self.exec.plan = None;
        self.exec.kept_log = None;
        self.exec.shown = None;
        self.exec.replace_pending = false;
        self.exec.origin = None;
        self.exec.paging = super::Paging::None;
        if matches!(self.results, super::Results::Rows(_)) {
            self.results = super::Results::Empty;
        }
    }

    /// The run ended (`failed`: it failed or was cancelled): a run that delivered no rows leaves
    /// the earlier ones (they say so); the pane shows the run's last result tab when it has
    /// rows and did not fail, else its Messages. A table tab shows its result or its error.
    pub fn run_ended(&mut self, failed: bool) {
        self.exec.replace_pending = false;
        // A table tab's query whose run brought no rows is not applied: its rows are still
        // those of the query before (never passed off as this one's answer).
        if let Some(tq) = self.doc.table_query.as_mut() {
            use super::table_query::Unapplied;
            let how = match self.exec.run.statements.last().map(|s| &s.outcome) {
                Some(super::runlog::StatementOutcome::Cancelled) => Unapplied::Cancelled,
                Some(super::runlog::StatementOutcome::Failed(_)) => Unapplied::Refused,
                _ => Unapplied::Ended,
            };
            tq.run_over(self.exec.query_id, how);
        }
        if self.is_table() {
            // Its rows or its error; the Chart tab shown before the run draws the new rows.
            if failed || self.exec.view != ResultView::Chart {
                self.exec.view = ResultView::Rows;
            }
            return;
        }
        let answered = self.exec.kept_log.is_none()
            && self.exec.shown.is_some()
            && self.exec.shown == self.answer_index()
            && matches!(self.results, super::Results::Rows(_));
        let last = self.result_tabs().last().copied().filter(|_| self.exec.kept_log.is_none());
        match last {
            _ if failed => self.exec.view = ResultView::Messages,
            // The Chart tab shown before the run shows the run's rows.
            _ if answered && self.exec.view == ResultView::Chart => {}
            _ if answered => self.exec.view = ResultView::Rows,
            Some(i) => self.show_result(i),
            None => self.exec.view = ResultView::Messages,
        }
        // The rows shown are a plan: the plan instead.
        if self.exec.view == ResultView::Rows
            && self.exec.plan.as_ref().is_some_and(|p| Some(ResultKey::first(p.index)) == self.exec.shown)
        {
            self.exec.view = ResultView::Plan;
        }
    }

    /// The server answered the allowlist's question `check` about a result's statement
    /// (`ResultSet::text_check`): `ok`, its text is known to be written in the settings its
    /// first page came in. Whether a result asked it.
    pub fn style_checked(&mut self, check: u64, ok: bool) -> bool {
        let mut asked = false;
        for rs in self.row_results_mut() {
            if rs.text_check.as_ref().is_some_and(|(c, _)| *c == check) {
                asked = true;
                if let Some((_, style)) = rs.text_check.take().filter(|_| ok) {
                    rs.text_in = Some(style);
                }
            }
        }
        asked
    }

    /// Every row result the tab keeps (shown or parked).
    pub fn row_results_mut(&mut self) -> impl Iterator<Item = &mut crate::widgets::grid::ResultSet> {
        let shown = match &mut self.results {
            super::Results::Rows(rs) => Some(rs.as_mut()),
            _ => None,
        };
        shown.into_iter().chain(self.exec.steps.values_mut().map(|p| &mut p.rs))
    }

    /// The tab's session was closed under it (a disconnect, the profile connected again, its
    /// attempt failed): nothing that session would answer is read. A run in progress ends here,
    /// cancelled, once, with the reason in its Messages; a count or a fetch of more rows stops
    /// and says so (Messages and the tab's status); no portal stays open, and the user's transaction is gone (the next run says so).
    /// Whether a run ended.
    pub fn session_closed(&mut self) -> bool {
        self.exec.lost_tx |= self.exec.tx_at_risk();
        let ended = match self.exec.running.take() {
            // An export says how it ended itself (its writer keeps what it wrote); so does an
            // Apply (`tx_reset`).
            // A peek's read stops: the peek says so (`App::sweep_peek`).
            Some(r) if r.export || r.apply || r.peek => false,
            Some(r) if !r.fetch && !r.count => {
                self.exec.run.answered(super::runlog::StatementOutcome::Cancelled, None);
                let note = Notice::new(datarig_i18n::Label::QueryCancelledSessionClosed, super::Level::Warning);
                self.exec.run.notes.push(note);
                if !matches!(self.results, Results::Rows(_)) {
                    self.results = Results::Cancelled;
                }
                self.run_ended(true);
                true
            }
            // A count or a fetch of more rows stops; said where it was announced, so its
            // announcement is not the last word.
            Some(r) => {
                let label = if r.estimate {
                    datarig_i18n::Label::ResultsEstimateSessionClosed
                } else if r.count {
                    datarig_i18n::Label::ResultsCountSessionClosed
                } else {
                    datarig_i18n::Label::ResultsFetchSessionClosed
                };
                let note = Notice::new(label, super::Level::Warning);
                self.exec.run.notes.push(note.clone());
                self.status = Some(note);
                false
            }
            None => false,
        };
        self.exec.resuming = None;
        self.exec.want_page = None;
        self.exec.paging = Paging::None;
        self.tx_reset();
        ended
    }

    /// The user's transaction began (`manual`: the session opened it for manual commit, with
    /// the app's idle `rollback` limit) at `began` by the app's clock and `wall` by the wall
    /// clock.
    pub fn block_began(
        &mut self,
        manual: bool,
        began: std::time::Instant,
        wall: std::time::SystemTime,
        rollback: Option<std::time::Duration>,
    ) {
        if !self.exec.in_block {
            self.exec.tx_epoch += 1;
            self.exec.in_block = true;
            let mut tx = super::tx::OpenTx::new(manual, began, wall);
            tx.rollback = rollback.filter(|_| manual);
            if let Some((_, entry, writes)) = self.exec.apply_tx.take().filter(|a| a.0 == self.exec.tx_epoch) {
                tx.book_apply(entry, writes);
            }
            self.exec.tx = Some(tx);
        }
    }

    /// The session ended (closed, lost, rebound): no transaction is open on it any more, and
    /// nothing asked of it is answered.
    pub fn tx_reset(&mut self) {
        self.exec.tx_open = false;
        self.apply_unanswered();
        // The server rolls the user's transaction back when its session ends.
        self.block_ended(TxEnd::RolledBack);
        // So it did the one an Apply left open whose opening was not reported yet (the Apply's
        // answer comes first).
        self.applied_gone(datarig_i18n::Label::EditAppliedGone);
        self.exec.ending = None;
        self.exec.autocommit_off = false;
        self.exec.isolation = None;
        self.exec.safety_rev += 1;
        self.exec.outside_offer = None;
    }

    /// An Apply sent on the session that ended is never answered: whether its changes are in
    /// the table is not known, and they are applied again only once the user says so. Said in
    /// the run's Messages and, after the event, in the status bar.
    fn apply_unanswered(&mut self) {
        let mut unanswered = false;
        for rs in self.row_results_mut() {
            if rs.edit.applying.take().is_some() {
                rs.edit.apply_unknown = true;
                unanswered = true;
            }
        }
        if unanswered {
            let note = Notice::new(datarig_i18n::Label::EditFailedUnknown, super::Level::Error);
            self.exec.run.notes.push(note.clone());
            self.edit_said = Some(note);
        }
    }

    /// The user's transaction ended (`end`: how, as far as the app can tell). Results read in
    /// it say it ended, and what an Apply did in it goes unless it was committed (said).
    pub fn block_ended(&mut self, end: TxEnd) {
        self.exec.tx = None;
        self.exec.manual_begun = None;
        self.exec.tx_from = None;
        self.exec.closing = None;
        if !self.exec.in_block {
            return;
        }
        self.exec.in_block = false;
        let epoch = self.exec.tx_epoch;
        // Only a commit the app knows of puts an Apply's changes in the table.
        let wrote = self.exec.applied_in_tx.take_if(|e| *e <= epoch);
        self.wrote_table |= end == TxEnd::Committed && wrote == Some(epoch);
        let mut gone = None;
        for rs in self.row_results_mut() {
            gone = rs.tx_ended(epoch, end).or(gone);
        }
        if let Some(label) = gone {
            self.edit_gone(label);
        }
    }

    /// What an Apply did in a transaction that has not ended yet goes from every result of the
    /// tab, said with `label` (the table may no longer hold it).
    fn applied_gone(&mut self, label: datarig_i18n::Label) {
        self.exec.applied_in_tx = None;
        let mut gone = false;
        for rs in self.row_results_mut() {
            gone |= rs.edit.drop_uncommitted(label);
        }
        if gone {
            self.edit_gone(label);
        }
    }

    /// Applied changes went: said in the run's Messages and, after the event, the status bar.
    fn edit_gone(&mut self, label: datarig_i18n::Label) {
        let note = Notice::new(label, super::Level::Warning);
        self.exec.run.notes.push(note.clone());
        self.edit_said = Some(note);
    }

    /// Statement `i` of the run succeeded: a savepoint statement (`SAVEPOINT`, `RELEASE`,
    /// `ROLLBACK TO`) in the transaction an Apply's changes are in leaves what the table holds
    /// unknown from them; they go, said. Only `ROLLBACK TO` may undo the Apply's write (the app
    /// does not know which savepoint came first): after `SAVEPOINT` or `RELEASE` its commit still
    /// marks the other tabs of the table.
    pub fn statement_done(&mut self, i: usize) {
        let Some(s) = self.exec.run.statements.get(i) else { return };
        let words = self.first_words(&s.sql, 4);
        let first = words.first().map(String::as_str);
        let to = || {
            words.iter().skip(1).take_while(|w| matches!(w.as_str(), "WORK" | "TRANSACTION" | "TO")).any(|w| w == "TO")
        };
        if first == Some("ROLLBACK") && to() {
            self.applied_gone(datarig_i18n::Label::EditAppliedSavepoint);
        } else if matches!(first, Some("SAVEPOINT" | "RELEASE")) {
            let wrote = self.exec.applied_in_tx;
            self.applied_gone(datarig_i18n::Label::EditAppliedSavepoint);
            self.exec.applied_in_tx = wrote;
        }
    }

    /// The first `n` words of `sql`, in capitals.
    fn first_words(&self, sql: &str, n: usize) -> Vec<String> {
        let Some(dialect) = self.exec.prepared.language().sql_dialect() else { return Vec::new() };
        datarig_core::sql::lexer::lex_in(sql, dialect)
            .into_iter()
            .filter(|t| t.is_word())
            .take(n)
            .map(|t| t.text(sql).to_ascii_uppercase())
            .collect()
    }

    /// How the statement that ended the user's transaction ended it, as far as the app can
    /// tell: rolled back by `ROLLBACK`/`ABORT`, a `COMMIT`/`END` of an aborted block, a
    /// `COMMIT` that failed (the server rolls back); committed by any other `COMMIT`/`END`.
    /// Anything else (a `PREPARE TRANSACTION`, a procedure that ended it, what the app cannot
    /// tell) is unknown.
    pub fn ending_outcome(&self) -> TxEnd {
        use super::runlog::StatementOutcome as O;
        let log = &self.exec.run;
        let Some(s) = self.ending_statement().and_then(|i| log.statements.get(i)) else { return TxEnd::Unknown };
        let words = self.first_words(&s.sql, 2);
        let first = words.first().map(String::as_str);
        let to = words.get(1).is_some_and(|w| w == "TO");
        match first {
            Some("ROLLBACK" | "ABORT") if !to => TxEnd::RolledBack,
            Some("COMMIT" | "END") if self.exec.tx_aborted || matches!(s.outcome, O::Failed(_)) => TxEnd::RolledBack,
            Some("COMMIT" | "END") => TxEnd::Committed,
            _ => TxEnd::Unknown,
        }
    }

    /// The statement of the last run that ended the user's transaction: the running one, else
    /// the last that ran.
    pub fn ending_statement(&self) -> Option<usize> {
        use super::runlog::StatementOutcome as O;
        let log = &self.exec.run;
        log.running().or_else(|| log.statements.iter().rposition(|s| !matches!(s.outcome, O::Waiting | O::NotRun)))
    }

    /// The shown row result.
    pub fn shown_rows_mut(&mut self) -> Option<&mut crate::widgets::grid::ResultSet> {
        match &mut self.results {
            super::Results::Rows(rs) => Some(rs),
            _ => None,
        }
    }

    /// Row result `i` and its grid, shown or parked.
    pub fn rows_of_mut(&mut self, i: ResultKey) -> Option<(&mut crate::widgets::grid::ResultSet, &mut GridState)> {
        match (&mut self.results, self.exec.shown) {
            (super::Results::Rows(rs), Some(s)) if s == i => Some((rs, &mut self.grid)),
            _ => self.exec.steps.get_mut(&i).map(|p| (&mut p.rs, &mut p.grid)),
        }
    }

    /// The result whose rows page: the first result set of the last statement of their run.
    pub fn answer_index(&self) -> Option<ResultKey> {
        self.rows_log().len().checked_sub(1).map(ResultKey::first)
    }

    /// The text of that statement.
    pub fn answer_sql(&self) -> &str {
        self.rows_log().statements.last().map_or("", |s| s.sql.as_str())
    }

    /// The rows of the run's last statement (the one that pages), wherever they are.
    pub fn answer_rows_mut(&mut self) -> Option<(&mut crate::widgets::grid::ResultSet, &mut GridState)> {
        let answer = self.answer_index()?;
        self.rows_of_mut(answer)
    }

    /// The text differs from what is on disk (or was never written).
    pub fn dirty(&self) -> bool {
        if self.doc.written && self.doc.saved_version == Some(self.editor.version()) {
            return false;
        }
        !self.doc.written || self.editor.text() != self.doc.saved
    }

    /// The saved query's path, if the tab is one.
    pub fn script(&self) -> Option<&str> {
        self.doc.script.as_deref()
    }

    /// The profile binding as `workspace.toml` and `scripts.toml` keep it: the tab's profile,
    /// else the one it keeps while that profile is unknown ([`Doc::kept_profile`]).
    pub fn saved_profile(&self) -> Option<ProfileId> {
        self.profile.or(self.doc.kept_profile)
    }
}

/// What `Space t u` needs to bring a closed tab back.
pub struct ClosedTab {
    pub kind: TabKind,
    /// A file tab's file (read again from disk when it comes back).
    pub file: Option<PathBuf>,
    /// A saved query's path (it is read again from disk when it comes back).
    pub script: Option<String>,
    pub console_id: String,
    pub profile: Option<ProfileId>,
    /// See [`Doc::kept_profile`].
    pub kept_profile: Option<ProfileId>,
    pub text: String,
    pub cursor: (usize, usize),
    /// Where it was (clamped when it comes back).
    pub index: usize,
    /// A console's file in the trash (see `workspace::trash_console`), once it is there.
    pub trashed: Option<String>,
    /// A table tab's table.
    pub table: Option<TableRef>,
    /// A table tab's query as its line held it applied (it comes back there, not run).
    pub query: Option<datarig_core::query::Query>,
    /// A table tab's view of its columns (it comes back with it).
    pub columns: super::table_view::TabColumns,
    /// A DDL tab's object.
    pub ddl: Option<datarig_core::driver::ddl::DdlObject>,
    /// A Monitor tab's interval.
    pub monitor: Option<datarig_core::config::MonitorInterval>,
    /// A Relations tab's starting table and walk.
    pub relations: Option<RelationsTab>,
    pub pane: PaneLayout,
    pub context: SessionContext,
    /// A console's number as its tab showed it (0: not a console): held while it is on the
    /// closed list, so it comes back with it (should another tab have it, a free one).
    pub console_no: u32,
    /// Which closed tab this is, for the life of the process (the tab list picks one by it).
    pub serial: u64,
}

/// The open tabs in display order. There may be none (the workspace then shows its empty
/// state); [`TabManager::active`] is then a blank stand-in that is never drawn and belongs to
/// no profile, and the actions that need a tab are not available (`app::action`).
pub struct TabManager {
    tabs: Vec<Tab>,
    active: usize,
    /// What [`TabManager::active`] gives while there is no tab.
    blank: Tab,
    next_id: u64,
    /// Last query-session generation handed out (shared by all tabs, never reused).
    generation: u64,
    /// Closed tabs, newest last.
    closed: VecDeque<ClosedTab>,
    /// The tab each profile used last.
    last_used: HashMap<ProfileId, TabId>,
    /// The tabs made active, most recent first (this run only; see [`TabManager::by_recent`]).
    recent: Vec<TabId>,
}

impl Default for TabManager {
    /// No tab.
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            // Id 0 is never handed out, so nothing ever finds the blank tab by its id.
            blank: Tab::new(TabId(0), TabKind::Console, None, Editor::new("")),
            next_id: 1,
            generation: 0,
            closed: VecDeque::new(),
            last_used: HashMap::new(),
            recent: Vec::new(),
        }
    }
}

impl TabManager {
    /// One console tab with `editor`.
    pub fn new(profile: Option<ProfileId>, editor: Editor) -> Self {
        let mut m = Self::default();
        m.open(TabKind::Console, profile, editor);
        m
    }

    fn new_id(&mut self) -> TabId {
        let id = TabId(self.next_id);
        self.next_id += 1;
        id
    }

    /// A new query-session generation: events of older sessions are dropped.
    pub fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// Open a tab right after the active one and make it active.
    pub fn open(&mut self, kind: TabKind, profile: Option<ProfileId>, editor: Editor) -> TabId {
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.insert(at, kind, profile, editor)
    }

    fn insert(&mut self, at: usize, kind: TabKind, profile: Option<ProfileId>, editor: Editor) -> TabId {
        let id = self.new_id();
        let at = at.min(self.tabs.len());
        let mut tab = Tab::new(id, kind, profile, editor);
        tab.binding = self.next_generation();
        if kind == TabKind::Console {
            tab.doc.console_no = self.free_console_no();
        }
        self.tabs.insert(at, tab);
        self.activate(at);
        id
    }

    /// Make tab `index` active; `false` when there is no such tab.
    pub fn activate(&mut self, index: usize) -> bool {
        let Some(t) = self.tabs.get(index) else { return false };
        if let Some(p) = t.profile {
            self.last_used.insert(p, t.id);
        }
        let id = t.id;
        self.recent.retain(|r| *r != id);
        self.recent.insert(0, id);
        self.active = index;
        true
    }

    /// Move `delta` tabs to the right (negative: left), wrapping around.
    pub fn cycle(&mut self, delta: isize) {
        let n = self.tabs.len() as isize;
        if n == 0 {
            return;
        }
        self.activate((self.active as isize + delta).rem_euclid(n) as usize);
    }

    /// Move the tab at `from` to index `to` (clamped to the last one); the others keep their
    /// order and the active tab stays the same tab. The tabs' numbers are their places, so they
    /// follow; a console's own number (its name) does not change. `false`: nothing moved.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tabs.len() {
            return false;
        }
        let to = to.min(self.tabs.len() - 1);
        if to == from {
            return false;
        }
        let active = self.tabs[self.active].id;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = self.position(active).unwrap_or(0);
        true
    }

    /// Remove tab `id` and remember it for [`TabManager::reopen`]. The active tab becomes the
    /// one to its right, or the new last one; closing the last tab leaves none.
    pub fn close(&mut self, id: TabId) -> Option<Tab> {
        let index = self.position(id)?;
        let tab = self.tabs.remove(index);
        self.last_used.retain(|_, t| *t != id);
        self.recent.retain(|r| *r != id);
        let serial = self.new_id().0;
        self.closed.push_back(ClosedTab {
            kind: tab.kind,
            script: tab.doc.script.clone(),
            file: tab.doc.file.as_ref().map(|f| f.path.clone()),
            console_id: tab.doc.console_id.clone(),
            profile: tab.profile,
            kept_profile: tab.doc.kept_profile,
            text: tab.editor.text(),
            cursor: (tab.editor.row, tab.editor.col),
            index,
            trashed: None,
            table: tab.doc.table.clone(),
            query: tab.doc.table_query.as_ref().map(|q| q.applied().clone()),
            columns: tab.doc.columns.clone(),
            ddl: tab.doc.ddl.as_ref().map(|d| d.object.clone()),
            monitor: tab.doc.monitor.as_ref().map(|m| m.interval),
            relations: tab.doc.relations.clone(),
            pane: tab.pane,
            context: tab.context.clone(),
            console_no: tab.doc.console_no,
            serial,
        });
        while self.closed.len() > REOPEN_LIMIT {
            self.closed.pop_front();
        }
        let active = if self.active > index || self.active == self.tabs.len() {
            self.active.saturating_sub(1)
        } else {
            self.active
        };
        if !self.tabs.is_empty() {
            self.activate(active.min(self.tabs.len() - 1));
        } else {
            self.active = 0;
        }
        Some(tab)
    }

    /// The most recently closed tab, taken off the list (see [`TabManager::reopen`]).
    pub fn take_closed(&mut self) -> Option<ClosedTab> {
        self.closed.pop_back()
    }

    /// Closed tab `serial`, taken off the list.
    pub fn take_closed_serial(&mut self, serial: u64) -> Option<ClosedTab> {
        let i = self.closed.iter().position(|c| c.serial == serial)?;
        self.closed.remove(i)
    }

    /// The closed tabs, newest first.
    pub fn closed(&self) -> impl Iterator<Item = &ClosedTab> {
        self.closed.iter().rev()
    }

    /// The open tabs by when they were last active: the active one, the ones made active
    /// before it from the most recent, then the ones not made active in this run in the tab
    /// bar's order.
    pub fn by_recent(&self) -> Vec<TabId> {
        let mut order: Vec<TabId> = Vec::with_capacity(self.tabs.len());
        if !self.tabs.is_empty() {
            order.push(self.active().id);
        }
        for id in self.recent.iter().chain(self.tabs.iter().map(|t| &t.id)) {
            if !order.contains(id) && self.get(*id).is_some() {
                order.push(*id);
            }
        }
        order
    }

    /// The most recently closed tab (still on the list).
    pub fn last_closed_mut(&mut self) -> Option<&mut ClosedTab> {
        self.closed.back_mut()
    }

    /// Drop the closed tab whose console is trashed file `name` (it was brought back from the
    /// trash another way).
    pub fn forget_trashed(&mut self, name: &str) {
        self.closed.retain(|c| c.trashed.as_deref() != Some(name));
    }

    /// Bring the most recently closed tab back where it was (a new id and no session).
    pub fn reopen(&mut self) -> Option<TabId> {
        let c = self.closed.pop_back()?;
        Some(self.reopen_closed(c))
    }

    /// Bring closed tab `c` back where it was (a new id and no session).
    pub fn reopen_closed(&mut self, c: ClosedTab) -> TabId {
        // One Monitor tab per profile: the open one, when there is one.
        if c.monitor.is_some()
            && let Some(i) = self.tabs.iter().position(|t| t.is_monitor() && t.profile == c.profile)
        {
            self.activate(i);
            return self.tabs[i].id;
        }
        let mut editor = Editor::new(&c.text);
        editor.row = c.cursor.0;
        editor.col = c.cursor.1;
        let id = self.insert(c.index, c.kind, c.profile, editor);
        // A console keeps its number unless another tab took it meanwhile.
        let taken = self.tabs.iter().any(|t| t.id != id && t.doc.console_no == c.console_no);
        if let Some(t) = self.get_mut(id) {
            if t.kind == TabKind::Console && c.console_no != 0 && !taken {
                t.doc.console_no = c.console_no;
            }
            t.doc.console_id = c.console_id;
            t.doc.script = c.script;
            t.doc.kept_profile = c.kept_profile;
            t.doc.table = c.table;
            t.doc.table_query = c.query.map(|q| Box::new(super::table_query::TableQuery::restored(q)));
            t.doc.columns = c.columns;
            t.pane = c.pane;
            t.context = c.context;
            // Not read again by itself: `r` reads it.
            if let Some(object) = c.ddl {
                t.replace_editor(Editor::read_only(""));
                t.doc.ddl = Some(DdlTab::new(object));
            }
            // It reads once it is shown.
            if let Some(interval) = c.monitor {
                t.replace_editor(Editor::read_only(""));
                t.doc.monitor = Some(super::monitor::MonitorTab::new(interval));
            }
            if let Some(r) = c.relations {
                t.replace_editor(Editor::read_only(""));
                t.doc.relations = Some(r);
            }
            if t.is_table() || t.is_ddl() || t.is_monitor() || t.is_relations() {
                // Not a text anybody wrote (a table's query, an object's DDL): nothing to save.
                t.doc.saved = t.editor.text();
                t.doc.written = true;
            }
        }
        id
    }

    /// The lowest console number no open tab and no console on the closed list has.
    pub fn free_console_no(&self) -> u32 {
        let held = |n: u32| {
            self.tabs.iter().any(|t| t.doc.console_no == n)
                || self.closed.iter().any(|c| c.kind == TabKind::Console && c.console_no == n)
        };
        (1..).find(|n| !held(*n)).unwrap_or(1)
    }

    /// Tab `id` became a console (a saved query whose file went away): it gets a number.
    pub fn number_console(&mut self, id: TabId) {
        let no = self.free_console_no();
        if let Some(t) = self.get_mut(id).filter(|t| t.doc.console_no == 0) {
            t.doc.console_no = no;
        }
    }

    /// The table tab of `table` on `profile` in `database` (`None`: the profile's own), if one
    /// is open: of several, the one used most recently ([`TabManager::by_recent`]).
    pub fn find_table(&self, profile: ProfileId, database: Option<&str>, table: &TableRef) -> Option<TabId> {
        self.table_tabs_by_recent(profile, database, table).next().map(|t| t.id)
    }

    /// The table tab of `table` on `profile` in `database` whose filter applied is exactly
    /// `filter` (the text as written), if one is open: of several, the one used most recently.
    pub fn find_table_filtered(
        &self,
        profile: ProfileId,
        database: Option<&str>,
        table: &TableRef,
        filter: &str,
    ) -> Option<TabId> {
        self.table_tabs_by_recent(profile, database, table)
            .find(|t| {
                t.doc.table_query.as_ref().and_then(|q| super::table_query::filter_text(q.applied())) == Some(filter)
            })
            .map(|t| t.id)
    }

    /// The open table tabs of `table` on `profile` in `database`, the one used most recently
    /// first.
    fn table_tabs_by_recent<'a>(
        &'a self,
        profile: ProfileId,
        database: Option<&'a str>,
        table: &'a TableRef,
    ) -> impl Iterator<Item = &'a Tab> + 'a {
        self.by_recent().into_iter().filter_map(|id| self.get(id)).filter(move |t| {
            t.is_table()
                && t.profile == Some(profile)
                && t.context.database.as_deref() == database
                && t.doc.table.as_ref() == Some(table)
        })
    }

    /// The DDL tab of `object` on `profile` in `database` (`None`: the profile's own), if one
    /// is open: asked for as `object`, or read as what `object` names (a name typed with `:ddl`
    /// that turned out to be that relation).
    pub fn find_ddl(
        &self,
        profile: ProfileId,
        database: Option<&str>,
        object: &datarig_core::driver::ddl::DdlObject,
    ) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|t| {
                t.profile == Some(profile)
                    && t.context.database.as_deref() == database
                    && t.doc.ddl.as_ref().is_some_and(|d| d.object == *object || d.name == Some(object.label()))
            })
            .map(|t| t.id)
    }

    /// Profile `profile` was deleted: closed tabs bound to it come back without a connection.
    pub fn unbind_closed(&mut self, profile: ProfileId) {
        for c in &mut self.closed {
            if c.profile == Some(profile) {
                c.profile = None;
            }
            if c.kept_profile == Some(profile) {
                c.kept_profile = None;
            }
        }
    }

    /// Put tab `tab` at `index` (restoring a workspace; it keeps its id and is not activated).
    pub fn insert_tab(&mut self, index: usize, mut tab: Tab) -> TabId {
        let id = self.new_id();
        tab.id = id;
        tab.binding = self.next_generation();
        // A console keeps its number unless another tab has it (or it has none yet).
        let taken = self.tabs.iter().any(|t| t.doc.console_no == tab.doc.console_no);
        if tab.kind == TabKind::Console && (tab.doc.console_no == 0 || taken) {
            tab.doc.console_no = self.free_console_no();
        }
        self.tabs.insert(index.min(self.tabs.len()), tab);
        id
    }

    /// The tab of saved query `script` (its path compared ignoring case).
    pub fn find_script(&self, script: &str) -> Option<TabId> {
        let key = datarig_core::scripts::name::fold(script);
        self.tabs
            .iter()
            .find(|t| t.doc.script.as_deref().is_some_and(|s| datarig_core::scripts::name::fold(s) == key))
            .map(|t| t.id)
    }

    /// Tab `id` runs on `profile` from now on, with the profile's defaults (a new tab
    /// generation).
    pub fn bind(&mut self, id: TabId, profile: Option<ProfileId>) {
        self.bind_in(id, profile, SessionContext::default());
    }

    /// Tab `id` runs on `profile` in `context` from now on (a new tab generation: what was
    /// bound to the old one is refused).
    pub fn bind_in(&mut self, id: TabId, profile: Option<ProfileId>, context: SessionContext) {
        let active = self.active().id == id;
        let binding = self.next_generation();
        let Some(t) = self.get_mut(id) else { return };
        t.profile = profile;
        t.context = context;
        t.doc.kept_profile = None;
        t.binding = binding;
        // What the old binding's session said of its language and its server is not this one's.
        t.exec.language = None;
        t.exec.facts = None;
        self.last_used.retain(|_, t| *t != id);
        if let (Some(p), true) = (profile, active) {
            self.last_used.insert(p, id);
        }
    }

    /// Closed tabs that [`TabManager::reopen`] can bring back.
    pub fn closed_count(&self) -> usize {
        self.closed.len()
    }

    /// The tab `profile` used last (the active one if it belongs to the profile).
    pub fn recent_for(&self, profile: ProfileId) -> Option<TabId> {
        let active = self.active();
        if active.profile == Some(profile) {
            return Some(active.id);
        }
        self.last_used
            .get(&profile)
            .copied()
            .filter(|id| self.get(*id).is_some())
            .or_else(|| self.tabs.iter().find(|t| t.profile == Some(profile)).map(|t| t.id))
    }

    pub fn position(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// The active tab (the blank stand-in while there is none).
    pub fn active(&self) -> &Tab {
        self.tabs.get(self.active).unwrap_or(&self.blank)
    }

    /// The active tab (while there is none, a fresh blank stand-in: what is written to it is
    /// dropped at the next call, never shown or saved).
    pub fn active_mut(&mut self) -> &mut Tab {
        if self.tabs.is_empty() {
            self.blank = Tab::new(TabId(0), TabKind::Console, None, Editor::new(""));
            return &mut self.blank;
        }
        &mut self.tabs[self.active]
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn get(&self, id: TabId) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Tab> {
        self.tabs.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.tabs.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }
}

#[cfg(test)]
mod tests;
