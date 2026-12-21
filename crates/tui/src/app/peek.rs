//! `K` in the grid: a peek at the rows a foreign key links, drawn full width right below the
//! cursor's row (#895). The cell's column in a key: the row it references (the keys `g d`
//! follows); otherwise the rows that reference this row (`g r`'s). Several keys: the chooser of
//! `g d` and `g r`, the pick peeks. Nothing opens, and the status line says why, for every
//! reason `g d` and `g r` refuse a row, and when the grid has too little room for it.
//!
//! The rows are read on the tab's own session (`DbCommand::Peek`, at most [`PEEK_ROWS`]), never
//! as a run: the tab's result and its paging stay as they are. The read goes through the checks
//! of a count (the allowlist, the read-only policy, what asks); it is refused while the tab runs.
//! A session that cannot answer it now says why (SQL Server with a transaction open): the peek
//! closes with that reason.
//!
//! MySQL, MariaDB, SQL Server and SQLite cannot read beside a result their session still holds
//! (paged, or being read): the peek then reads on a session of its own ([`OwnRead`]; SQLite: a
//! second connection to the file), opened as the tab's is (the profile's session plan and
//! checks, the tab's database) and closed with the answer, and its title says so. Only outside
//! a transaction (a session of its own would not see its changes), and only when both sessions
//! show values alike, as the engine says ([`OwnValues`]): MySQL's time zone and character set
//! said and the same, SQL Server's settings as a session opens with (its `TEXTSIZE`); refused
//! with the reason otherwise.
//!
//! The peek has the keys while it is open ([`Ctx::GridPeek`]): it moves, views and copies its
//! own cells; `g d` / `g r` open its rows in a table tab and close it; nothing in it changes a
//! row, and it is one level only. It closes with `Esc` (the outer rows scrolled back to where
//! they were), and with anything that takes the outer rows or the focus away
//! ([`App::sweep_peek`]).

use super::copy::{CopyFormat, CopyScope};
use super::follow_key::{Choice, FollowOpen, Way};
use super::relations::RelationsAction as RA;
use super::tabs::ResultView;
use super::*;
use crate::keymap::Target;
use crate::widgets::grid::{CellRef, GapBody, GridState, PEEK_MIN_LINES, ResultSet, peek_rows};
use datarig_core::driver::{DbError, PeekedRows};
use datarig_core::engine::OwnValues;
use datarig_core::export::{self, Kind};
use datarig_core::query::{self, Query, TableName};

/// The most rows a peek reads (whether there are more is said).
pub const PEEK_ROWS: usize = 100;

/// What a peek shows.
pub enum PeekState {
    /// Its read is on its way.
    Reading,
    /// The rows it read (none: no row matches).
    Rows(Box<ResultSet>),
    /// Why it read nothing.
    Failed(Msg),
}

/// The row `K` was pressed on: the chooser's pick peeks only while the cursor is still there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeekFrom {
    pub tab: TabId,
    pub result: u64,
    pub page: usize,
    pub row: usize,
}

/// What `K` would peek at from the cursor's cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeekAt {
    /// The rows of one table, by its name without the schema (cut in the middle when long).
    Table(String),
    /// Rows of one of several tables: `K` asks which key.
    Tables(usize),
}

/// The most columns of a table's name in the hint line and the menu.
const PEEK_NAME: usize = 24;

/// A peek below the grid's row.
pub struct Peek {
    /// The key followed: the table and the filter of its rows (what `g d` / `g r` open).
    pub open: FollowOpen,
    /// The statement that reads them.
    pub sql: String,
    /// The outer row it is below, the result, page and shown columns it was opened on.
    pub anchor: usize,
    pub result: u64,
    pub page: usize,
    pub vis_rev: u64,
    /// Where the outer rows were scrolled when it opened (`Esc` puts them back).
    pub top: usize,
    pub state: PeekState,
    /// The query id of its read on its way.
    pub asked: Option<u64>,
    /// Its own grid's cursor and view.
    pub grid: GridState,
    /// Where it was drawn last, all its lines.
    pub area: Rect,
    /// The session of its own its read is on, while it is on its way.
    pub own: Option<OwnRead>,
    /// Its rows were read on a session of its own (its title says so).
    pub own_read: bool,
}

/// A peek's read on a session of its own, while the tab's session holds a result (MySQL,
/// MariaDB): closed with the answer, or when the peek goes.
pub struct OwnRead {
    session: Option<Session>,
    generation: u64,
    /// What the own session must agree with the tab's session on, as the tab's was when the
    /// read was sent; and what the own session says, once it does.
    expect: Expect,
    values: Option<datarig_core::driver::SessionValues>,
    as_opened: Option<bool>,
}

/// What a session of its own must say before its peek is shown (the engine's
/// [`OwnValues`](datarig_core::engine::OwnValues)).
enum Expect {
    /// The values the tab's session reads in.
    Values(datarig_core::driver::SessionValues),
    /// Settings as every session opens with.
    AsOpened,
    /// Nothing.
    Nothing,
}

impl Drop for OwnRead {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            s.close();
        }
    }
}

impl Peek {
    /// The generation of the session of its own its read is on, while it is on its way.
    pub fn own_generation(&self) -> Option<u64> {
        self.own.as_ref().map(|o| o.generation)
    }

    /// The rows it read, once they came.
    pub fn rows(&self) -> Option<&ResultSet> {
        match &self.state {
            PeekState::Rows(rs) => Some(rs),
            PeekState::Reading | PeekState::Failed(_) => None,
        }
    }

    /// The text it shows in place of rows, if any (reading, none found, failed).
    pub fn text(&self, i18n: &I18n) -> Option<String> {
        match &self.state {
            PeekState::Reading => Some(i18n.label(Label::PeekReading).to_string()),
            PeekState::Rows(rs) if rs.rows.is_empty() => Some(
                i18n.label(match self.open.way {
                    Way::Referenced => Label::FollowNotFound,
                    Way::Referencing => Label::FollowNoneReference,
                })
                .to_string(),
            ),
            PeekState::Rows(_) => None,
            PeekState::Failed(m) => Some(i18n.msg(m).to_string()),
        }
    }

    /// What it asks of the grid's lines, `width` columns wide.
    pub fn body(&self, i18n: &I18n, width: u16) -> GapBody {
        match (&self.state, self.text(i18n)) {
            (_, Some(t)) => GapBody::Text(crate::text::wrap_words(&t, (width as usize).saturating_sub(2).max(1)).len()),
            (PeekState::Rows(rs), None) => GapBody::Rows(rs.rows.len()),
            _ => GapBody::Text(1),
        }
    }

    /// The count its title says on the right: the rows, the cursor's among more than are shown,
    /// or the first ones read of more. `lines`: the grid's data lines.
    pub fn count(&self, lines: usize) -> Option<Msg> {
        let PeekState::Rows(rs) = &self.state else { return None };
        let n = rs.rows.len();
        if n == 0 {
            return Some(Msg::PeekRows { count: 0 });
        }
        Some(if rs.more {
            Msg::PeekFirst { count: n as u64 }
        } else if n > peek_rows(n, lines) {
            Msg::PeekAt { at: (self.grid.row + 1).to_string(), count: n as u64 }
        } else {
            Msg::PeekRows { count: n as u64 }
        })
    }
}

impl App {
    /// A peek of the active tab has the keys: the grid focused on its rows.
    pub fn peek_focused(&self) -> bool {
        !self.tabs.is_empty()
            && self.focus == Focus::Results
            && self.tab().peek.is_some()
            && self.tab().exec.view == ResultView::Rows
    }

    /// The rows of the active tab's peek and its own grid, while it has the keys and some rows:
    /// what the inspector shows, and whose cells the pointer lights.
    pub(crate) fn peek_rows(&self) -> Option<(&ResultSet, &GridState)> {
        let p = self.peek_focused().then(|| self.tab().peek.as_deref())??;
        p.rows().filter(|rs| !rs.rows.is_empty()).map(|rs| (rs, &p.grid))
    }

    /// `K` would peek from the active tab's cursor cell: the grid focused with no peek open, and
    /// a key through the cell that can be followed (`g d`'s way) or, with none through it, one
    /// referencing the row (`g r`'s). The keys as read, no database call: asked on every frame
    /// (the hint line, the menu).
    pub fn peek_acts(&self) -> bool {
        self.peek_at().is_some()
    }

    /// The cursor's value is itself a key `K` peeks through (#963): a foreign key's value, or a
    /// column of a key other rows reference (each column of a key of several, of every such key
    /// that can be followed). Its value is underlined; another value of a row `K` peeks from is
    /// plain data, not a link, though `K` acts there too. Asked on every frame.
    pub fn peek_on_key(&self) -> bool {
        self.peek_choices().is_some_and(|c| c.iter().any(|(open, keyed)| open.is_ok() && *keyed))
    }

    /// What `K` would peek at from the active tab's cursor cell ([`App::peek_acts`]).
    pub fn peek_at(&self) -> Option<PeekAt> {
        let choices = self.peek_choices()?;
        let mut tables: Vec<_> = choices.iter().filter_map(|(c, _)| c.as_ref().ok()).map(|o| &o.table).collect();
        tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        tables.dedup();
        match tables.as_slice() {
            [] => None,
            [t] => Some(PeekAt::Table(crate::text::cut_middle(&crate::text::sanitize_cell(&t.name), PEEK_NAME))),
            many => Some(PeekAt::Tables(many.len())),
        }
    }

    /// The keys `K` would choose from on the active tab's cursor cell, each with whether the
    /// cell is one of its columns on this row's side; none while it cannot peek at all.
    fn peek_choices(&self) -> Option<Vec<(Choice, bool)>> {
        if self.tabs.is_empty() || self.focus != Focus::Results || self.tab().peek.is_some() {
            return None;
        }
        let choices = match self.follow_choices_keyed(Way::Referenced) {
            Ok(c) => c,
            Err(off) if matches!(off.notice.msg, Msg::Label(Label::FollowNoKey)) => {
                self.follow_choices_keyed(Way::Referencing).ok()?
            }
            Err(_) => return None,
        };
        Some(choices.into_iter().map(|(_, open, keyed)| (open, keyed)).collect())
    }

    /// What the hint line says `K` does on the cursor's cell.
    pub(super) fn peek_hint(&self) -> Option<Localized> {
        Some(self.i18n.msg(&match self.peek_at()? {
            PeekAt::Table(table) => Msg::HintPeekAt { table },
            PeekAt::Tables(n) => Msg::HintPeekAtTables { count: n as u64 },
        }))
    }

    /// The grid's hint line entry for `K` without what it peeks at.
    pub(crate) fn peek_hint_short(&self) -> Option<(String, Localized)> {
        let ctx = Some(self.key_context()).filter(|c| matches!(c, Ctx::Grid | Ctx::GridMatches))?;
        let key = self.keymap.hint_keys(Action::Relations(RA::Peek), ctx, self.enhanced_keys)?;
        Some((crate::keymap::keys::label(&key), self.i18n.label(Label::HintPeek)))
    }

    /// What the grid's menu says `K` does on the cursor's cell.
    pub(super) fn peek_menu_label(&self) -> Option<Localized> {
        Some(self.i18n.msg(&match self.peek_at()? {
            PeekAt::Table(table) => Msg::MenuPeekAt { table },
            PeekAt::Tables(n) => Msg::MenuPeekAtTables { count: n as u64 },
        }))
    }

    /// The key that opens the rows of a key followed `way` in a tab, as the grid binds it.
    fn open_key(&self, way: Way) -> String {
        let a = match way {
            Way::Referenced => RA::Referenced,
            Way::Referencing => RA::Referencing,
        };
        self.key_for(Action::Relations(a), Ctx::Grid)
    }

    /// The way the open peek follows its key (`g d`'s when none is open).
    fn peek_way(&self) -> Way {
        self.tab().peek.as_ref().map_or(Way::Referenced, |p| p.open.way)
    }

    /// `K` in the grid: the key through the cell peeked at, the one referencing the row
    /// otherwise; several asked about; why none can be, said.
    pub(super) fn peek_key(&mut self) {
        self.close_search_prompt();
        if self.peek_focused() {
            let key = self.open_key(self.peek_way());
            return self.flash(Notice::new(Msg::PeekOneLevel { key }, Level::Info));
        }
        if self.tabs.is_empty() {
            return;
        }
        if self.peek_busy() {
            return;
        }
        let (way, choices) = match self.follow_choices(Way::Referenced) {
            Ok(c) => (Way::Referenced, c),
            Err(off) if matches!(off.notice.msg, Msg::Label(Label::FollowNoKey)) => {
                match self.follow_choices(Way::Referencing) {
                    Ok(c) => (Way::Referencing, c),
                    Err(off) => return self.flash(off.notice),
                }
            }
            Err(off) => return self.flash(off.notice),
        };
        if self.peek_no_room(way) {
            return;
        }
        if let [(_, choice)] = choices.as_slice() {
            return match choice.clone() {
                Ok(open) => self.peek_start(open),
                Err(off) => self.flash(off.notice),
            };
        }
        self.choose_key(way, choices, true);
    }

    /// The tab runs (a peek reads on its session): said, `true`.
    fn peek_busy(&mut self) -> bool {
        if !self.tab_busy(self.tab().id) {
            return false;
        }
        // A result still being read: on a session of its own where it can be (MySQL, MariaDB),
        // else said as the session would answer a peek then.
        if self.peek_on_own() {
            return false;
        }
        if self.tab().exec.running.is_some_and(|r| r.fetch) {
            self.flash(Notice::new(Label::PeekResultHeld, Level::Warning));
        } else {
            self.flash_busy();
        }
        true
    }

    /// Too few data lines (as drawn last) for the cursor's row, a peek of one row and a line
    /// more: said with the key that opens it in a tab, `true`.
    fn peek_no_room(&mut self, way: Way) -> bool {
        if self.tab().grid.page_rows >= PEEK_MIN_LINES {
            return false;
        }
        let key = self.open_key(way);
        self.flash(Notice::new(Msg::PeekTooSmall { key }, Level::Warning));
        true
    }

    /// The row `K` peeks from: the active tab's, its result, page and cursor row.
    pub(super) fn peek_from(&self) -> Option<PeekFrom> {
        let t = self.tab();
        let Results::Rows(rs) = &t.results else { return None };
        Some(PeekFrom { tab: t.id, result: rs.id, page: t.grid.page, row: t.grid.row })
    }

    /// The key picked in the chooser `K` opened on row `from`: peeked at after the checks `K`
    /// makes, while the cursor is still on that row; or why not is said.
    pub(super) fn peek_picked(&mut self, choices: Vec<Choice>, from: Option<PeekFrom>, value: Option<String>) {
        let Some(choice) = value.and_then(|v| v.parse::<usize>().ok()).and_then(|i| choices.into_iter().nth(i)) else {
            return;
        };
        let open = match choice {
            Ok(open) => open,
            Err(off) => return self.flash(off.notice),
        };
        if self.tabs.is_empty() || self.peek_busy() {
            return;
        }
        if from.is_none() || self.peek_from() != from {
            let key = self.key_for(Action::Relations(RA::Peek), Ctx::Grid);
            return self.flash(Notice::new(Msg::PeekRowChanged { key }, Level::Warning));
        }
        if self.peek_no_room(open.way) {
            return;
        }
        self.peek_start(open);
    }

    /// The statement that reads the rows of key `o` on tab `id`'s session, in the order of the
    /// table's key, past the checks of a table tab's filter and those a count goes by; or why
    /// there is none.
    fn peek_sql(&self, id: TabId, pid: ProfileId, o: &FollowOpen) -> Result<String, Notice> {
        let Some(d) = self.tab_dialect(id) else {
            return Err(Notice::new(Msg::PeekFailed { error: String::new() }, Level::Warning));
        };
        let table =
            TableName { database: o.database.clone(), schema: o.table.schema.clone(), name: o.table.name.clone() };
        let refused = |why: String| Notice::new(Msg::PeekFailed { error: why }, Level::Warning);
        let Some(t) = self.tabs.get(id) else { return Err(refused(String::new())) };
        let target = query::Target::new(d, Vec::new());
        // The filter as a table tab's is checked (it is written here, never typed): anything
        // but a plain verdict is refused.
        let read_only = self.read_only(pid).then(|| self.read_only_context(id, pid));
        match query::check_filter_in(&o.filter, &table, &target, &self.classifier(id), read_only.as_ref()) {
            Ok(query::FilterVerdict::Clear) => {}
            Ok(query::FilterVerdict::NeedsConfirm(_)) => {
                return Err(refused(self.i18n.label(Label::RepeatWrites).to_string()));
            }
            Err(r) => return Err(refused(super::table_query::refusal_why(&self.i18n, &r))),
        }
        let order = peek_order(self.tab_keys(t), &o.table)
            .into_iter()
            .map(|col| query::OrderKey { col, dir: query::Dir::Asc, nulls: None, origin: query::KeyOrigin::User })
            .collect();
        let q = Query {
            filter: Some(query::Filter { text: o.filter.clone(), recognised: None }),
            order,
            ..Query::table(table)
        };
        let sql = query::compile(&q, &target).sql;
        t.exec.prepared.repeatable(&sql).map_err(|r| refused(self.i18n.msg(&super::pages::why(&r)).to_string()))?;
        let statements = vec![sql.clone()];
        if let Some(n) = self.unsupported(id, &statements).or_else(|| self.read_only_refusal(id, pid, &statements)) {
            return Err(n);
        }
        if !self.dangerous(id, pid, &statements).is_empty() {
            return Err(refused(self.i18n.label(Label::RepeatWrites).to_string()));
        }
        Ok(sql)
    }

    /// Open the peek of key `o` below the active tab's cursor row and read its rows.
    fn peek_start(&mut self, open: FollowOpen) {
        let id = self.tab().id;
        let Some(pid) = self.tab().profile else { return };
        // Never a peek left reading: the tab's session is free before it opens.
        if self.peek_busy() {
            return;
        }
        let sql = match self.peek_sql(id, pid, &open) {
            Ok(sql) => sql,
            Err(n) => return self.flash(n),
        };
        let t = self.tab_mut();
        let Results::Rows(rs) = &t.results else { return };
        let peek = Peek {
            open,
            sql,
            anchor: t.grid.row,
            result: rs.id,
            page: t.grid.page,
            vis_rev: t.grid.vis_rev,
            top: t.grid.top,
            state: PeekState::Reading,
            asked: None,
            grid: GridState::default(),
            area: Rect::default(),
            own: None,
            own_read: false,
        };
        t.grid.detached = false;
        t.peek = Some(Box::new(peek));
        self.peek_send();
    }

    /// Read the active tab's peek (again): on the tab's session, refused while it runs; on a
    /// session of its own while the tab's holds a result (MySQL, MariaDB).
    fn peek_send(&mut self) {
        let id = self.tab().id;
        if self.peek_on_own() {
            return self.peek_send_own();
        }
        if self.tab_busy(id) {
            return self.flash_busy();
        }
        if !(self.answer_here() || self.kept_answer_here()) {
            self.peek_close(true);
            return self.flash(Notice::new(Label::ResultsPageStale, Level::Warning));
        }
        let now = self.now();
        let t = self.tab_mut();
        let qid = t.exec.query_id;
        let Some(p) = t.peek.as_deref_mut() else { return };
        p.asked = Some(qid);
        p.state = PeekState::Reading;
        p.grid = GridState::default();
        let sql = p.sql.clone();
        self.drop_cell_hover();
        let t = self.tab_mut();
        t.exec.running = Some(Running {
            id: qid,
            started: now,
            fetch: false,
            count: false,
            estimate: false,
            cancelling: None,
            stopping: false,
            refused: false,
            export: false,
            apply: false,
            peek: true,
        });
        self.send_tab(id, DbCommand::Peek { id: qid, sql, max_rows: PEEK_ROWS });
    }

    /// Whether the active tab's peek reads on a session of its own: its session (MySQL,
    /// MariaDB, SQL Server, SQLite) holds a result, paged or being read.
    fn peek_on_own(&self) -> bool {
        let t = self.tab();
        let held = matches!(t.exec.paging, Paging::Open { .. }) || t.exec.running.is_some_and(|r| r.fetch);
        held && self.tab_prepared_language(t.id).engine().spec().session.peek_on_own_session()
    }

    /// Read the active tab's peek on a session of its own (see the module), or say why not.
    fn peek_send_own(&mut self) {
        let t = self.tab();
        let id = t.id;
        let in_tx =
            t.exec.in_block || t.exec.autocommit_off || matches!(t.exec.paging, Paging::Open { in_block: true, .. });
        let rule = self.tab_prepared_language(id).engine().spec().session.own_session_values();
        let refused = match (in_tx, rule) {
            (true, _) => Err(Notice::new(Label::PeekOwnTx, Level::Warning)),
            (false, OwnValues::Said) => match t.exec.values.clone() {
                None => Err(Notice::new(Label::PeekOwnUnknown, Level::Warning)),
                Some(v) => Ok(Expect::Values(v)),
            },
            // Not known, or a setting of the tab's own: a session of its own could show its
            // values otherwise.
            (false, OwnValues::AsOpened) => match t.exec.as_opened {
                Some(true) => Ok(Expect::AsOpened),
                Some(false) | None => Err(Notice::new(Label::PeekOwnSettings, Level::Warning)),
            },
            (false, OwnValues::Always) => Ok(Expect::Nothing),
        };
        let cfg = t.profile.and_then(|p| self.conns.get(p)).filter(|c| c.connected).and_then(|c| c.resolved.clone());
        let expect = match (refused, cfg.as_ref()) {
            (Err(n), _) => return self.peek_refused(n),
            (Ok(_), None) => return self.peek_refused(Notice::new(Label::PeekSessionClosed, Level::Warning)),
            (Ok(v), Some(cfg)) => match self.session_checks(cfg) {
                Ok(()) => v,
                Err(n) => return self.peek_refused(n),
            },
        };
        let Some(cfg) = cfg else { return };
        let context = self.tab().context.clone();
        let generation = self.tabs.next_generation();
        let Some(session) = self.open_session(&cfg, SessionRole::Query, EventTarget::Peek(id), generation, context)
        else {
            return self.peek_refused(Notice::new(Label::PeekSessionClosed, Level::Warning));
        };
        let Some(p) = self.tab_mut().peek.as_deref_mut() else {
            session.close();
            return;
        };
        session.send(DbCommand::Peek { id: generation, sql: p.sql.clone(), max_rows: PEEK_ROWS });
        p.asked = Some(generation);
        p.state = PeekState::Reading;
        p.grid = GridState::default();
        p.own_read = false;
        // A read before it (read again) is closed with its session.
        p.own = Some(OwnRead { session: Some(session), generation, expect, values: None, as_opened: None });
        self.drop_cell_hover();
    }

    /// The active tab's peek is not read: it closes, and the status line says why.
    fn peek_refused(&mut self, n: Notice) {
        self.peek_close(true);
        self.flash(n);
    }

    /// The generation of tab `id`'s peek's session of its own, while its read is on its way.
    pub(in crate::app) fn peek_own_generation(&self, id: TabId) -> Option<u64> {
        self.tabs.get(id)?.peek.as_deref()?.own_generation()
    }

    /// An event of tab `id`'s peek's session of its own: its values, the answer (said as the
    /// tab's session's answer is, after the values were found the same), or its end.
    pub(in crate::app) fn peek_own_event(&mut self, id: TabId, ev: DbEvent) {
        let Some(own) = self.tabs.get_mut(id).and_then(|t| t.peek.as_deref_mut()).and_then(|p| p.own.as_mut()) else {
            return;
        };
        let generation = own.generation;
        let said = matches!(own.expect, Expect::Values(_));
        let result = match ev {
            DbEvent::SessionValues(v) => {
                own.values = Some(v);
                return;
            }
            DbEvent::ValuesAsOpened(as_opened) => {
                own.as_opened = Some(as_opened);
                return;
            }
            DbEvent::Peeked { id: q, result } if q == generation => {
                let same = match &own.expect {
                    Expect::Values(v) => own.values.as_ref() == Some(v),
                    Expect::AsOpened => own.as_opened == Some(true),
                    Expect::Nothing => true,
                };
                match result {
                    Ok(_) if !same => Err(None),
                    Ok(rows) => Ok(rows),
                    Err(e) => Err(Some(e)),
                }
            }
            DbEvent::ConnectFailed { error, .. } | DbEvent::Lost { error } => Err(Some(error)),
            _ => return,
        };
        let null = self.i18n.label(Label::ResultsNull).to_string();
        let text = match &result {
            Err(Some(DbError::NotRepeatable(r))) => self.i18n.msg(&super::pages::why(r)).to_string(),
            Err(Some(e)) => self.db_error_text(e),
            _ => String::new(),
        };
        let Some(p) = self.tabs.get_mut(id).and_then(|t| t.peek.as_deref_mut()) else { return };
        // Closed with the answer.
        p.own = None;
        p.asked = None;
        match result {
            Ok(r) => {
                p.state = PeekState::Rows(Box::new(ResultSet::in_memory(r.columns, r.rows, r.more, &null)));
                p.grid = GridState::default();
                p.own_read = true;
            }
            Err(None) if said => p.state = PeekState::Failed(Msg::Label(Label::PeekOwnDiffers)),
            Err(None) => p.state = PeekState::Failed(Msg::Label(Label::PeekOwnSettings)),
            Err(Some(DbError::LockTimeout(_))) => p.state = PeekState::Failed(Msg::Label(Label::PeekLocked)),
            Err(Some(_)) => p.state = PeekState::Failed(Msg::PeekFailed { error: text }),
        }
    }

    /// The rows of tab `id`'s peek read `qid` came, or why not. An answer of no peek open (or
    /// of another read) is not shown.
    pub(in crate::app) fn on_peeked(&mut self, id: TabId, qid: u64, result: Result<PeekedRows, DbError>) {
        let null = self.i18n.label(Label::ResultsNull).to_string();
        let text = match &result {
            Err(DbError::NotRepeatable(r)) => self.i18n.msg(&super::pages::why(r)).to_string(),
            Err(e) => self.db_error_text(e),
            Ok(_) => String::new(),
        };
        let Some(t) = self.tabs.get_mut(id) else { return };
        if !t.exec.running.is_some_and(|r| r.peek && r.id == qid) {
            return;
        }
        t.exec.running = None;
        let Some(p) = t.peek.as_deref_mut().filter(|p| p.asked == Some(qid)) else { return };
        p.asked = None;
        let way = p.open.way;
        let refused = match result {
            Ok(r) => {
                p.state = PeekState::Rows(Box::new(ResultSet::in_memory(r.columns, r.rows, r.more, &null)));
                p.grid = GridState::default();
                None
            }
            Err(DbError::ResultHeld) => Some(Msg::Label(Label::PeekResultHeld)),
            Err(DbError::TxWouldRollBack) => Some(Msg::PeekTxOpen { key: self.open_key(way) }),
            Err(DbError::LockTimeout(_)) => {
                p.state = PeekState::Failed(Msg::Label(Label::PeekLocked));
                None
            }
            Err(_) => {
                p.state = PeekState::Failed(Msg::PeekFailed { error: text });
                None
            }
        };
        if let Some(m) = refused {
            if self.tab().id == id {
                self.peek_close(true);
            } else if let Some(t) = self.tabs.get_mut(id) {
                t.peek = None;
            }
            self.tab_status(id, Notice::new(m, Level::Warning));
        }
    }

    /// Close the active tab's peek; `restore`: the outer rows scrolled back to where they were
    /// (while they are the same rows).
    pub(super) fn peek_close(&mut self, restore: bool) {
        if self.tabs.is_empty() {
            return;
        }
        if self.tab().peek.is_none() {
            return;
        }
        // The rows below it move back up under the pointer.
        self.drop_cell_hover();
        let t = self.tab_mut();
        let Some(p) = t.peek.take() else { return };
        let same = matches!(&t.results, Results::Rows(rs) if rs.id == p.result) && t.grid.page == p.page;
        if restore && same {
            t.grid.top = p.top;
        }
    }

    /// A peek closes with what it was opened on: the focus out of the grid (or on its query
    /// bar), another tab, other rows, page or columns shown, the outer cursor moved. A read
    /// that stopped without an answer (its session closed) says so in it.
    pub(super) fn sweep_peek(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.tab().id;
        let focused = self.focus == Focus::Results && !self.bar_focused() && !self.bar_editing();
        let mut closed = false;
        for t in self.tabs.iter_mut() {
            let Some(p) = t.peek.as_deref_mut() else { continue };
            // A read on the tab's session ends with its run; one on a session of its own is on
            // its way while that session is open.
            if p.asked.is_some() && p.own.is_none() && !t.exec.running.is_some_and(|r| r.peek) {
                p.asked = None;
                p.state = PeekState::Failed(Msg::Label(Label::PeekSessionClosed));
            }
            let same = matches!(&t.results, Results::Rows(rs) if rs.id == p.result) && t.grid.page == p.page;
            let holds = t.id == active
                && focused
                && same
                && t.exec.view == ResultView::Rows
                && t.grid.vis_rev == p.vis_rev
                && t.grid.row == p.anchor;
            if !holds {
                if same {
                    t.grid.top = p.top;
                }
                t.peek = None;
                t.grid.gap = None;
                closed |= t.id == active;
            }
        }
        if closed {
            self.drop_cell_hover();
        }
    }

    /// Before a frame is drawn: no peek is on screen yet (no area takes the
    /// pointer).
    pub(crate) fn peek_frame_start(&mut self) {
        for p in self.tabs.iter_mut().filter_map(|t| t.peek.as_deref_mut()) {
            p.area = Rect::default();
        }
    }

    /// After a frame is drawn: a peek it did not draw (the results pane or the screen too short
    /// for it, another view in its place) closes and says so, so that no key, copy or click acts
    /// on rows not on screen.
    pub(crate) fn peek_frame_end(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let Some(way) = self.tab().peek.as_deref().filter(|p| p.area.height == 0).map(|p| p.open.way) else {
            return;
        };
        self.peek_close(true);
        self.tab_mut().grid.gap = None;
        let key = self.open_key(way);
        self.flash(Notice::new(Msg::PeekTooSmall { key }, Level::Warning));
    }

    /// An action while the peek has the keys: its own, and the grid's it takes over; `false`
    /// for any other (it runs as usual).
    pub(super) fn peek_action(&mut self, a: Action) -> bool {
        match a {
            // The format `y` and `Y` copy in is the outer grid's; the peek's is TSV.
            Action::Grid(GridAction::CopyDefault) => self.peek_copy_only(),
            Action::Grid(g) => self.peek_grid(g),
            Action::Relations(RA::Referenced | RA::Referencing) => {
                let Some(open) = self.tab().peek.as_ref().map(|p| p.open.clone()) else { return false };
                self.peek_close(true);
                self.follow_open(open);
            }
            Action::Relations(RA::Peek) => self.peek_key(),
            Action::Relations(RA::PeekClose) => self.peek_close(true),
            Action::Relations(RA::PeekRead) | Action::RunStatement => self.peek_send(),
            Action::Edit(_) => self.peek_read_only(),
            // The selection's copy is the peek's cell (TSV); other formats are the outer grid's.
            Action::Copy(CopyScope::Selection, CopyFormat::Tsv | CopyFormat::TsvPlain) => self.peek_copy(false),
            Action::Copy(CopyScope::Selection, _) => self.peek_copy_only(),
            // What acts on the outer rows, their cursor, view, columns or query (or a menu of
            // them): not while the peek has the keys.
            Action::Copy(CopyScope::Fetched, _)
            | Action::GridSearch(_)
            | Action::OpenMenu
            | Action::DetailStep(_)
            | Action::ResultTab(_)
            | Action::PageNext
            | Action::PagePrev
            | Action::CountRows
            | Action::ExplainAsPlan
            | Action::Plan(_)
            | Action::Chart(_)
            | Action::Relations(_)
            | Action::Export
            | Action::Table(_)
            | Action::Changes(_) => self.peek_not_here(),
            // The app, the tabs, the other panes, the editor, the session: as usual (what takes
            // the outer rows or the focus away closes the peek, [`App::sweep_peek`]; a results
            // pane too short for it, [`App::peek_frame_end`]).
            Action::CancelQuery
            | Action::OpenCommands
            | Action::ShowCompletions
            | Action::ExternalEdit
            | Action::Suspend
            | Action::FormatSql
            | Action::ToggleComment
            | Action::DismissOnboarding
            | Action::TabMenu
            | Action::NewProfile
            | Action::TestConnection
            | Action::TestCurrent
            | Action::QuickConnect
            | Action::EditProfile
            | Action::DuplicateProfile
            | Action::EditCurrent
            | Action::Disconnect
            | Action::DisconnectCurrent
            | Action::ReconnectCurrent
            | Action::TxCommit
            | Action::TxRollback
            | Action::TxSummary
            | Action::OpenConsole
            | Action::SetTabConnection
            | Action::SetTabContext
            | Action::SetLanguage(_)
            | Action::FocusNext
            | Action::FocusPrev
            | Action::Quit
            | Action::SetIcons(_)
            | Action::ToggleIcons
            | Action::SetDefaultSource(_)
            | Action::Help
            | Action::HelpAll
            | Action::WhatsNew
            | Action::StatusMessage
            | Action::UpdateStatus
            | Action::PaneBack
            | Action::Zoom
            | Action::ToggleExplorer
            | Action::ExplorerWidth(_)
            | Action::NewTab
            | Action::CloseTab
            | Action::ReopenTab
            | Action::DuplicateTab
            | Action::TabList
            | Action::NextTab
            | Action::PrevTab
            | Action::GotoTab(_)
            | Action::MoveTab(_)
            | Action::GrabTab
            | Action::ScriptSave
            | Action::ScriptSaveAs
            | Action::ScriptRename
            | Action::ScriptOpen
            | Action::FileOpen
            | Action::FileSaveAs
            | Action::ScriptDelete
            | Action::PickKeyFile
            | Action::PickExportPath
            | Action::NewTunnel
            | Action::NewEnvironment
            | Action::NewSession
            | Action::SaveAsTunnel
            | Action::SessionView
            | Action::FormSessionView
            | Action::OpenSettings
            | Action::ToggleDetail
            | Action::DetailTab
            | Action::Explorer(_)
            | Action::Panel(_)
            | Action::ReloadDdl
            | Action::DdlToConsole
            | Action::CopyDdl
            | Action::Explain(_)
            | Action::Monitor(_)
            | Action::FilterDialog(_) => return false,
        }
        true
    }

    /// An action on the outer rows while the peek has the keys: said, nothing acts.
    fn peek_not_here(&mut self) {
        let close = self.key_for(Action::Relations(RA::PeekClose), Ctx::GridPeek);
        self.flash(Notice::new(Msg::PeekNotHere { close }, Level::Info));
    }

    /// A copy in another format than the peek's: said, with the keys that copy in it.
    fn peek_copy_only(&mut self) {
        let key = |a: Action| self.key_for(a, Ctx::GridPeek);
        let (cell, row) = (key(Action::Grid(GridAction::CopyCell)), key(Action::Grid(GridAction::CopyRow)));
        let close = key(Action::Relations(RA::PeekClose));
        self.flash(Notice::new(Msg::PeekCopyOnly { cell, row, close }, Level::Info));
    }

    /// A command of the command line while the peek has the keys: one that acts on the outer
    /// rows is refused (`Err`, said on the command line); a copy of the selection as TSV copies
    /// the peek's cell (`Ok(true)`); any other runs as usual (`Ok(false)`).
    pub(super) fn peek_command(&mut self, command: super::command::Command, arg: &str) -> Result<bool, Notice> {
        use super::command::Command as C;
        let close = self.key_for(Action::Relations(RA::PeekClose), Ctx::GridPeek);
        let words: Vec<String> = arg.split_whitespace().map(str::to_lowercase).collect();
        match command {
            // Every table's history: not the outer rows'.
            C::Filter if words == ["history", "clear", "all"] => Ok(false),
            C::Where | C::OrderBy | C::Filter | C::Export => Err(Notice::new(Msg::PeekNotHere { close }, Level::Error)),
            C::Copy => {
                let tsv = words.first().and_then(|w| CopyFormat::parse(w)).is_some_and(|f| f == CopyFormat::TsvPlain);
                if tsv && words.len() == 2 && words[1] == CopyScope::Selection.name() {
                    self.overlays.close(OverlayKind::Commands);
                    self.peek_copy(false);
                    return Ok(true);
                }
                let key = |a: Action| self.key_for(a, Ctx::GridPeek);
                let (cell, row) = (key(Action::Grid(GridAction::CopyCell)), key(Action::Grid(GridAction::CopyRow)));
                Err(Notice::new(Msg::PeekCopyOnly { cell, row, close }, Level::Error))
            }
            _ => Ok(false),
        }
    }

    /// A key that changes rows, in the peek: said, nothing changes.
    fn peek_read_only(&mut self) {
        let key = self.open_key(self.peek_way());
        self.flash(Notice::new(Msg::PeekReadOnly { key }, Level::Info));
    }

    /// Keys no action of the peek claims: one that changes rows in the grid says it is read
    /// only here.
    pub(super) fn peek_forward(&mut self, keys: &[crate::keymap::KeyChord]) {
        if let (Some(Target::Action(Action::Edit(_))), _) = self.keymap.resolve_seq(Ctx::Grid, keys) {
            self.peek_read_only();
        }
    }

    /// A grid key in the peek: on its own rows.
    fn peek_grid(&mut self, g: GridAction) {
        let i18n = &self.i18n;
        let t = self.tabs.active_mut();
        let Some(p) = t.peek.as_deref_mut() else { return };
        let PeekState::Rows(rs) = &p.state else { return };
        let (total, ncols) = (rs.rows.len(), rs.columns.len());
        if total == 0 || ncols == 0 {
            return;
        }
        let grid = &mut p.grid;
        let page = grid.page_rows.max(1) as isize;
        grid.detached = false;
        match g {
            GridAction::Down => grid.move_row(1, total),
            GridAction::Up => grid.move_row(-1, total),
            GridAction::Left => grid.move_col(-1, ncols),
            GridAction::Right => grid.move_col(1, ncols),
            GridAction::PageDown => grid.move_row(page, total),
            GridAction::PageUp => grid.move_row(-page, total),
            GridAction::HalfDown => grid.move_row(page / 2, total),
            GridAction::HalfUp => grid.move_row(-page / 2, total),
            GridAction::Top => grid.row = 0,
            GridAction::Bottom => grid.row = total - 1,
            GridAction::FirstCol => grid.go_to(grid.row, 0),
            GridAction::LastCol => grid.go_to(grid.row, ncols - 1),
            GridAction::ViewCell => {
                let (row, col) = (grid.row.min(total - 1), grid.col.min(ncols - 1));
                if let Some((column, text)) = crate::widgets::grid::viewer_text_of(rs, row, col, i18n) {
                    self.overlays.push(Overlay::CellViewer(Viewer { column, text, scroll: 0, view_h: 1 }));
                }
            }
            GridAction::CopyCell => self.peek_copy(false),
            GridAction::CopyRow => self.peek_copy(true),
            // No selection in a peek; its copy format is TSV ([`App::peek_copy_only`]).
            GridAction::CopyDefault | GridAction::Select | GridAction::SelectRows | GridAction::SelectAll => {}
        }
    }

    /// `y` / `Y` in the peek: the cursor's value, or its row as TSV with the header line.
    fn peek_copy(&mut self, row: bool) {
        let t = self.tab();
        let Some(PeekState::Rows(rs)) = t.peek.as_deref().map(|p| &p.state) else { return };
        let Some(g) = t.peek.as_deref().map(|p| &p.grid) else { return };
        let (r, c) = (g.row.min(rs.rows.len().saturating_sub(1)), g.col.min(rs.columns.len().saturating_sub(1)));
        let value = |c: usize| match rs.cell(r, c) {
            CellRef::Here(v) => v.clone(),
            _ => None,
        };
        // A value its code page does not let be read whole, or that may have come cut: refused,
        // as any copy refuses it.
        let cols: Vec<usize> = if row { (0..rs.columns.len()).collect() } else { vec![c] };
        let values: Vec<Option<String>> = cols.iter().map(|&c| value(c)).collect();
        for (&c, v) in cols.iter().zip(&values) {
            let m = &rs.columns[c].meta;
            let why = v.as_deref().and_then(|v| {
                export::code_page_refused(&m.name, m.ascii_whole_only, m.undecodable, v)
                    .or_else(|| export::cut_refused(&m.name, m.may_be_cut))
            });
            if let Some(r) = why {
                let (column, reason) = (r.column, self.not_whole_reason(&r.why));
                return self.flash(Notice::new(Msg::CopyNotWhole { column, reason }, Level::Warning));
            }
        }
        let text = if row {
            let columns: Vec<export::Column> = rs
                .columns
                .iter()
                .map(|c| export::Column { name: &c.meta.name, kind: Kind::of_column(&c.meta) })
                .collect();
            let mut w = export::Writer::new(export::Format::Tsv { header: true }, &columns);
            w.rows(&[values.iter().map(|v| v.as_deref()).collect()]);
            w.finish()
        } else {
            values.into_iter().next().flatten().unwrap_or_default()
        };
        match self.deliver(&text) {
            Ok(m) => {
                let method = self.method_text(m);
                self.flash_peek_copied(r..r + 1, cols);
                let done = if row { Msg::PeekCopiedRow { method } } else { Msg::PeekCopiedCell { method } };
                let done = Notice::new(done, Level::Success);
                self.show_status(done.clone());
                self.flash(done);
            }
            Err(msg) => {
                let failed = Notice::new(msg, Level::Error);
                self.show_status(failed.clone());
                self.flash(failed);
            }
        }
    }

    /// A left click at (x, y) on the results while a peek is open: in it, its cell (a second
    /// click views it), and `true`; elsewhere the peek closes first (the outer rows stay as
    /// they are on screen) and the click acts as usual.
    pub(super) fn peek_click(&mut self, x: u16, y: u16, double: bool) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let t = self.tabs.active_mut();
        let Some(p) = t.peek.as_deref_mut() else { return false };
        if !rect_holds(p.area, x, y) {
            self.peek_close(false);
            return false;
        }
        // Its bottom line (its keys) is no row of it.
        if y + 1 == p.area.y + p.area.height {
            return true;
        }
        let hit = match &p.state {
            PeekState::Rows(rs) => p.grid.click(x, y, rs.rows.len()),
            _ => false,
        };
        if hit && double {
            self.pointer.last_click = None;
            self.peek_grid(GridAction::ViewCell);
        }
        true
    }

    /// The wheel at (x, y) on the results while a peek is open: over it, its rows scroll
    /// (`true`); elsewhere it closes first and the wheel acts as usual.
    pub(super) fn peek_wheel(&mut self, x: u16, y: u16, rows: isize, chars: isize) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let t = self.tabs.active_mut();
        let Some(p) = t.peek.as_deref_mut() else { return false };
        if !rect_holds(p.area, x, y) {
            self.peek_close(false);
            return false;
        }
        if let PeekState::Rows(rs) = &p.state {
            let was = (p.grid.top, p.grid.x_off);
            p.grid.scroll(rows, chars, rs.rows.len());
            if (p.grid.top, p.grid.x_off) != was {
                self.drop_cell_hover();
            }
        }
        true
    }
}

/// The columns a peek of `table` is ordered by, so the rows read (and the first ones of more)
/// are the same each time: its primary key, else its shortest unique key of `NOT NULL` columns
/// (the first of that length); none when the keys do not say (an unordered read).
fn peek_order(keys: &super::conn::Keys, table: &super::tabs::TableRef) -> Vec<String> {
    let super::conn::Keys::Loaded(k, _) = keys else { return Vec::new() };
    let Some(t) = k.table_id(&table.schema, &table.name).and_then(|id| k.table(id)) else { return Vec::new() };
    let Some(sets) = t.key_sets.as_ref().filter(|_| !t.keys_unknown) else { return Vec::new() };
    let not_null = |key: &&Vec<i16>| key.iter().all(|n| t.columns.get(n).is_some_and(|c| c.not_null == Some(true)));
    let key = sets
        .primary
        .as_ref()
        .or_else(|| sets.unique.iter().filter(|k| !k.is_empty()).filter(not_null).min_by_key(|k| k.len()));
    key.and_then(|key| key.iter().map(|n| t.columns.get(n).map(|c| c.name.clone())).collect::<Option<Vec<_>>>())
        .unwrap_or_default()
}

/// Whether (x, y) is in `r`.
fn rect_holds(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}
