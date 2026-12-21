//! The columns hidden from table tabs' grids. Each table tab has its own ([`TabColumns`]): a
//! change in one tab changes no other open tab. The last change of a table's tabs is also kept
//! for the table in `<state>/table-view.toml` ([`datarig_core::table_view`], mode 0600 on Unix):
//! its saved view, which a new tab of the table starts from. A copy of a tab starts from the
//! tab's, a reopened tab and one the workspace brings back from what they had. A view only:
//! the query stays `SELECT *`, every column is still read, and only the grid leaves them out
//! (export, the chart, the inspector and edits see every column).
//!
//! The same goes for whether a tab reads its table's invisible columns (MySQL's and MariaDB's
//! `INVISIBLE`, which `SELECT *` leaves out) too (`Space r u`, off by default). Chosen, the tab's
//! reads name them after `*`, as its keys read on its session as it is now list them; while
//! those keys are not known, a run waits for them, and without them it reads `SELECT *`.
//! Copies and exports read what the tab reads.
//!
//! `C` in the grid hides the cursor's column (and the column menu's entry); the filter and sort
//! dialog hides and shows them (`Space` or `C` on its column list). Each change is one the
//! dialog's undo brings back, as a change of the query is.
//!
//! The file is read the first time a table tab shows its rows. A file that is there but cannot
//! be used is said once; hidden columns are then kept for the session only, and the file is
//! never written over (unknown is not absent). Without a state directory (a second instance)
//! they live in memory only. Writes go to a thread of their own as the filter history's do: the
//! latest text only, a second after the last change, and before the app quits. A name no longer
//! among a table's columns is dropped only once the table's catalogue was read, never from the
//! columns of a result.

use super::filter_history::{DEBOUNCE, LogLine, Out, QUIT_FLUSH, Saved, Write, Writer, unix_secs};
use super::table_query::OrderKeysState;
use super::*;
use datarig_core::engine::Fact;
use datarig_core::fault::{Fault, FaultKind};
use datarig_core::table_view::{self as tv, TableView, Unreadable};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

/// The file as far as the app knows it.
#[derive(Default, PartialEq, Eq)]
enum Held {
    /// Not read yet.
    #[default]
    NotLoaded,
    /// Read (or not there): what is hidden is written back to it.
    Loaded,
    /// There but not usable: what is hidden is kept for the session only, never written.
    Unreadable,
}

/// A table tab's own view of its table's columns. `None`: the table's saved one, taken when
/// the tab first needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabColumns {
    /// The names of the columns hidden from its grid, each once.
    pub hidden: Option<Vec<String>>,
    /// Its reads name the table's invisible columns too.
    pub invisible: Option<bool>,
}

/// The hidden columns' state in the app.
#[derive(Default)]
pub struct TableViewState {
    held: Held,
    /// What is hidden, per table (from the file, then as changed).
    view: TableView,
    /// Changed since the last write was sent.
    dirty: bool,
    /// When the next write is due.
    due: Option<Instant>,
    writer: Option<Writer>,
    /// The number of the last write sent.
    seq: u64,
    /// Headless: the writer's answers, and how many are still to come.
    local: Option<(mpsc::Sender<AppEvent>, mpsc::Receiver<AppEvent>)>,
    pending: Arc<AtomicUsize>,
}

impl App {
    /// What is hidden, read from the file the first time. A file that cannot be used is said
    /// once (and recorded in the error log, never its text); the hidden columns are then the
    /// session's own.
    fn table_view_held(&mut self) -> &mut TableView {
        if self.table_view.held == Held::NotLoaded {
            let read = match self.paths.table_view_file() {
                None => Ok(TableView::default()),
                Some(path) => tv::load(&path).map_err(|u| (u, path)),
            };
            match read {
                Ok(v) => {
                    self.table_view.view = v;
                    self.table_view.held = Held::Loaded;
                }
                Err((u, path)) => {
                    self.table_view.held = Held::Unreadable;
                    let error = self.table_view_unreadable(u, &path);
                    self.flash(Notice::new(Msg::TableViewUnavailable { error }, Level::Warning));
                }
            }
        }
        &mut self.table_view.view
    }

    /// Why the file at `path` cannot be used, in words; the error log gets what failed and the
    /// path.
    fn table_view_unreadable(&mut self, u: Unreadable, path: &std::path::Path) -> String {
        let at = path.display().to_string();
        let fault = match u {
            Unreadable::Io(kind) => Fault::new(FaultKind::Io(kind), at.clone()),
            Unreadable::Malformed { line } => Fault::new(FaultKind::Toml { line }, at.clone()),
            Unreadable::TooLarge => Fault::other(format!("{at}: larger than the read limit")),
            Unreadable::Newer(version) => Fault::other(format!("{at}: version {version}")),
            Unreadable::NotAFile => Fault::other(format!("{at}: not a plain file")),
        };
        let why = fault_reason(&fault);
        if let Some(log) = self.paths.errors_log()
            && let Some(w) = self.table_view_writer()
        {
            w.log(LogLine { log, context: "table_view.unreadable", fault });
        }
        match u {
            Unreadable::Io(_) | Unreadable::Malformed { .. } => self.reason_text(&why),
            Unreadable::TooLarge => self.i18n.label(Label::TableHistoryTooLarge).to_string(),
            Unreadable::Newer(version) => {
                self.i18n.msg(&Msg::TableHistoryNewer { version: version.to_string() }).to_string()
            }
            Unreadable::NotAFile => self.i18n.msg(&Msg::TableHistoryNotAFile { path: at }).to_string(),
        }
    }

    /// The names of the columns hidden from table tab `id`'s grid (none for any other tab):
    /// its own, else its table's saved ones as far as the file was read.
    pub fn hidden_columns(&self, id: TabId) -> Vec<String> {
        let Some(key) = self.filter_history_key(id) else { return Vec::new() };
        let own = self.tabs.get(id).and_then(|t| t.doc.columns.hidden.clone());
        own.unwrap_or_else(|| self.table_view.view.hidden(&key).to_vec())
    }

    /// Table tab `id` takes its table's saved view (the file read first) for what it has none
    /// of yet. The file is read also when the tab has its own view of everything: its later
    /// changes are kept as the table's saved view, which is written only once the file was read.
    pub(super) fn table_view_seed(&mut self, id: TabId) {
        let Some(key) = self.filter_history_key(id) else { return };
        let view = self.table_view_held();
        let (hidden, invisible) = (view.hidden(&key).to_vec(), view.invisible(&key));
        let own = self.tabs.get(id).map(|t| t.doc.columns.clone()).unwrap_or_default();
        if own.hidden.is_some() && own.invisible.is_some() {
            return;
        }
        if let Some(t) = self.tabs.get_mut(id) {
            let hidden = t.doc.columns.hidden.get_or_insert(hidden).clone();
            t.doc.columns.invisible.get_or_insert(invisible);
            if let Some(tq) = t.doc.table_query.as_mut() {
                tq.hidden = hidden;
            }
        }
    }

    /// Whether table tab `id` reads its table's invisible columns too (chosen; off by default),
    /// its view taken first. Never on an engine that does not name them.
    pub(super) fn invisible_chosen(&mut self, id: TabId) -> bool {
        if self.filter_history_key(id).is_none() {
            return false;
        }
        let named = matches!(self.tab_prepared_language(id).engine().spec().catalogue.invisible(), Fact::Known(()));
        if !named {
            return false;
        }
        self.table_view_seed(id);
        self.tabs.get(id).is_some_and(|t| t.doc.columns.invisible == Some(true))
    }

    /// [`App::invisible_chosen`] as far as known now: the tab's own choice, else its table's as
    /// far as the file was read (not read yet: not chosen).
    fn invisible_chosen_now(&self, id: TabId) -> bool {
        let Some(key) = self.filter_history_key(id) else { return false };
        let own = self.tabs.get(id).and_then(|t| t.doc.columns.invisible);
        own.unwrap_or_else(|| self.table_view.view.invisible(&key))
    }

    /// The invisible columns of table tab `id`'s table, in the catalogue's order, as its keys
    /// read on its metadata session as it is now list them: `None` while they are not read
    /// there.
    pub(super) fn invisible_columns(&self, id: TabId) -> Option<Vec<String>> {
        let t = self.tabs.get(id)?;
        let tq = t.doc.table_query.as_ref()?;
        let on = self.keys_on(t)?;
        match &tq.order_keys {
            OrderKeysState::Known { on: o, keys } if *o == on => {
                Some(keys.columns.as_ref()?.iter().filter(|c| c.invisible).map(|c| c.name.clone()).collect())
            }
            _ => None,
        }
    }

    /// The invisible columns a read of table tab `id` names after `*`: those its keys list when
    /// they were chosen, else none (`SELECT *`).
    pub(super) fn invisible_to_read(&mut self, id: TabId) -> Vec<String> {
        if !self.invisible_chosen(id) {
            return Vec::new();
        }
        self.invisible_columns(id).unwrap_or_default()
    }

    /// Why table tab `id`'s invisible columns cannot be chosen now: its engine has none or does
    /// not read them, its keys are not read yet, or its table has none. `None` when they can
    /// (and always while they are chosen: they can be left out again).
    pub(crate) fn invisible_refusal(&self, id: TabId) -> Option<Notice> {
        if let Fact::No(why) = self.tab_prepared_language(id).engine().spec().catalogue.invisible() {
            let why = self.i18n.msg(&super::engine_why::why_text(&why)).to_string();
            return Some(Notice::new(Msg::TableInvisibleRefused { why }, Level::Info));
        }
        if self.invisible_chosen_now(id) {
            return None;
        }
        match self.invisible_columns(id) {
            None => Some(Notice::new(Label::TableInvisibleKeysUnknown, Level::Info)),
            Some(names) if names.is_empty() => Some(Notice::new(Label::TableInvisibleNone, Level::Info)),
            Some(_) => None,
        }
    }

    /// `Space r u`: the active table tab's invisible columns read too, or left out again, and
    /// its rows read again; no other tab changes. Kept as its table's saved choice too (a new
    /// tab of the table starts from it). Refused with why ([`App::invisible_refusal`]).
    pub(super) fn table_toggle_invisible(&mut self) {
        let id = self.tab().id;
        if let Some(n) = self.invisible_refusal(id) {
            return self.flash(n);
        }
        if self.tab_busy(id) {
            return self.flash_busy();
        }
        let Some(key) = self.filter_history_key(id) else { return };
        let on = !self.invisible_chosen(id);
        if let Some(t) = self.tabs.get_mut(id) {
            t.doc.columns.invisible = Some(on);
        }
        let now = unix_secs(self.wall_now());
        if self.table_view.view.set_invisible(key, on, now) {
            self.table_view_changed();
        }
        self.table_rerun(id);
        let notice = if on {
            let names = self.invisible_columns(id).unwrap_or_default().join(", ");
            Notice::new(Msg::TableInvisibleRead { names }, Level::Info)
        } else {
            Notice::new(Label::TableInvisibleLeftOut, Level::Info)
        };
        self.flash(notice);
    }

    /// Table tab `id`'s grid shows what the tab hides: its columns of those names are left out
    /// (the cursor moves off them), its search looks again once that changed. Names the table's
    /// catalogue, as read, no longer has are dropped (from the tab's and the table's saved
    /// view). Its columns the catalogue says hold JSON documents are shown as JSON.
    pub(super) fn table_view_sync(&mut self, id: TabId) {
        let Some(key) = self.filter_history_key(id) else { return };
        // Only a list of the table's columns read from its catalogue is a word on what it has.
        // With it, the names of those it says hold JSON documents though their type is text.
        let (catalogue, json): (Option<Vec<String>>, Vec<String>) = self
            .tabs
            .get(id)
            .and_then(|t| {
                let tq = t.doc.table_query.as_ref()?;
                let on = self.keys_on(t)?;
                match &tq.order_keys {
                    OrderKeysState::Known { on: o, keys } if *o == on => keys.columns.as_ref(),
                    _ => None,
                }
            })
            .map_or((None, Vec::new()), |c| {
                let json = c.iter().filter(|c| c.json).map(|c| c.name.clone()).collect();
                (Some(c.iter().map(|c| c.name.clone()).collect()), json)
            });
        self.table_view_seed(id);
        if let Some(cat) = catalogue {
            let names: Vec<&str> = cat.iter().map(String::as_str).collect();
            if self.table_view.view.prune(&key, &names) {
                self.table_view_changed();
            }
            if let Some(h) = self.tabs.get_mut(id).and_then(|t| t.doc.columns.hidden.as_mut()) {
                h.retain(|n| names.contains(&n.as_str()));
            }
        }
        let Some(t) = self.tabs.get_mut(id) else { return };
        let hidden = t.doc.columns.hidden.clone().unwrap_or_default();
        if let Some(tq) = t.doc.table_query.as_mut() {
            tq.hidden = hidden.clone();
        }
        let table = t.doc.table.clone();
        let Results::Rows(rs) = &mut t.results else { return };
        // A column of the table the catalogue says holds JSON documents, though its type is
        // text (MariaDB's JSON): its values are shown as JSON; its kind stays text.
        if let Some(table) = &table {
            for c in &mut rs.columns {
                if let Some(datarig_core::driver::ColumnOrigin::Named { schema, table: of, column }) = &c.meta.origin
                    && *schema == table.schema
                    && *of == table.name
                    && json.contains(column)
                {
                    c.meta.json = true;
                }
            }
        }
        let mask: Vec<bool> = rs.columns.iter().map(|c| hidden.contains(&c.meta.name)).collect();
        let total = rs.columns.len();
        let before = t.grid.vis_rev;
        t.grid.set_hidden(mask, total);
        if t.grid.vis_rev != before {
            self.grid_search_columns_changed(id);
        }
    }

    /// Table tab `id`'s hidden columns become `names` (each once); only that tab shows it,
    /// and it is kept as its table's saved view (a new tab of the table starts from it).
    /// `record`: the change before it is kept for the dialog's undo (not when a run sent with
    /// it kept it already). Whether anything of the tab changed.
    pub(crate) fn set_hidden_columns(&mut self, id: TabId, names: &[String], record: bool) -> bool {
        let Some(key) = self.filter_history_key(id) else { return false };
        self.table_view_seed(id);
        let mut after: Vec<String> = Vec::new();
        for n in names {
            if !after.contains(n) {
                after.push(n.clone());
            }
        }
        let before = self.hidden_columns(id);
        if before == after {
            return false;
        }
        if let Some(t) = self.tabs.get_mut(id) {
            t.doc.columns.hidden = Some(after.clone());
        }
        if record && let Some(tq) = self.table_query_mut(id) {
            tq.before_last = Some(tq.applied().clone());
            tq.before_hidden = Some(before);
        }
        let now = unix_secs(self.wall_now());
        if self.table_view.view.set(key, &after, now) {
            self.table_view_changed();
        }
        self.table_view_sync(id);
        true
    }

    /// Table tab `id`'s view of its columns as `workspace.toml` keeps it: what it has of its
    /// own, each left out (the table's saved one then) only when it is the default and the
    /// table's saved one, as read, is too.
    pub(super) fn tab_columns_state(&self, id: TabId) -> (Option<Vec<String>>, Option<bool>) {
        let Some(key) = self.filter_history_key(id) else { return (None, None) };
        let Some(t) = self.tabs.get(id) else { return (None, None) };
        let read = self.table_view.held != Held::NotLoaded;
        let hidden = t
            .doc
            .columns
            .hidden
            .clone()
            .filter(|h| !h.is_empty() || !read || !self.table_view.view.hidden(&key).is_empty());
        let invisible = t.doc.columns.invisible.filter(|on| *on || !read || self.table_view.view.invisible(&key));
        (hidden, invisible)
    }

    /// Column `col` of the active tab's rows, hidden from its grid, shown again (as the dialog
    /// shows it: one change its undo brings back), and said.
    pub(super) fn show_column(&mut self, col: usize) {
        let id = self.tab().id;
        let name = match &self.tab().results {
            Results::Rows(rs) => rs.columns.get(col).map(|c| c.meta.name.clone()),
            _ => None,
        };
        let Some(name) = name else { return };
        let names: Vec<String> = self.hidden_columns(id).into_iter().filter(|n| *n != name).collect();
        if !self.set_hidden_columns(id, &names, true) {
            return;
        }
        let column = crate::text::escape_controls(&name);
        self.flash(Notice::new(Msg::ChangesColumnShown { column }, Level::Info));
    }

    /// The active tab's grid has no cell at its cursor: its rows have columns and the cursor's
    /// is hidden (with every column hidden, the cursor stays on the last one, which addresses
    /// nothing until a column is shown again).
    pub(super) fn grid_no_cell(&self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let t = self.tab();
        matches!(&t.results, Results::Rows(rs) if !rs.columns.is_empty() && !t.grid.shown(t.grid.col))
    }

    /// What a key that reads or writes the cursor's cell or the selection says when the grid
    /// has no cell there ([`App::grid_no_cell`]): how to show a column again.
    pub(super) fn no_cell_notice(&self) -> Notice {
        let open = self.key_for(Action::Table(super::table_filter::TableAction::EditFilter), Ctx::Grid);
        Notice::new(Msg::TableAllHidden { open }, Level::Info)
    }

    /// Said ([`App::no_cell_notice`]) when the grid has no cell at its cursor: then a key that
    /// reads or writes cells does nothing.
    pub(super) fn refused_without_cell(&mut self) -> bool {
        if !self.grid_no_cell() {
            return false;
        }
        self.flash(self.no_cell_notice());
        true
    }

    /// `C`: the cursor's column hidden from the grid; the cursor goes to the next column shown.
    pub(super) fn table_hide_column(&mut self) {
        let column = match &self.tab().results {
            Results::Rows(rs) => rs.columns.get(self.tab().grid.col).map(|c| c.meta.name.clone()),
            _ => None,
        };
        let Some(column) = column else {
            return self.flash(Notice::new(Label::TableSortNoColumns, Level::Info));
        };
        self.table_hide(&column);
    }

    /// Column `column` of the active tab's rows hidden from its grid.
    pub(super) fn table_hide(&mut self, column: &str) {
        let id = self.tab().id;
        self.close_search_prompt();
        let mut names = self.hidden_columns(id);
        if !names.iter().any(|n| n == column) {
            names.push(column.to_string());
        }
        self.set_hidden_columns(id, &names, true);
    }

    /// What is hidden changed: written a second after the last change (never while the file
    /// cannot be used).
    fn table_view_changed(&mut self) {
        if self.table_view.held == Held::Loaded {
            self.table_view.dirty = true;
            self.table_view.due = Some(self.now() + DEBOUNCE);
        }
    }

    /// The writer thread, started the first time; `None` when it cannot start.
    fn table_view_writer(&mut self) -> Option<&Writer> {
        if self.table_view.writer.is_none() {
            self.table_view.writer = Writer::spawn("datarig-table-view", Box::new(tv::write)).ok();
        }
        self.table_view.writer.as_ref()
    }

    /// When the next write of the hidden columns is due.
    pub(super) fn table_view_due(&self) -> Option<Instant> {
        self.table_view.due
    }

    /// The timer: the write that is due.
    pub(super) fn table_view_tick(&mut self, now: Instant) {
        if self.table_view.due.is_some_and(|d| now >= d) {
            self.table_view_send();
        }
    }

    /// Send the text to the writer when it changed. Nothing is written without a state
    /// directory this instance may write, nor when the file could not be used.
    fn table_view_send(&mut self) {
        self.table_view.due = None;
        if !std::mem::take(&mut self.table_view.dirty) || self.table_view.held != Held::Loaded {
            return;
        }
        let Some(path) = self.state_dir().map(|s| s.join(tv::FILE)) else { return };
        let text = self.table_view.view.to_toml();
        let out = match &self.tx {
            Some(tx) => Out::App(tx.clone()),
            None => {
                self.table_view.pending.fetch_add(1, Ordering::SeqCst);
                Out::Local(self.table_view.local.get_or_insert_with(mpsc::channel).0.clone())
            }
        };
        self.table_view.seq += 1;
        let seq = self.table_view.seq;
        let log = self.paths.errors_log();
        let Some(writer) = self.table_view_writer() else {
            let error = std::io::Error::other("the writer thread cannot start");
            return out.send(AppEvent::TableView(Saved { seq, path, result: Err(error) }));
        };
        let (event, context) = (AppEvent::TableView as fn(Saved) -> AppEvent, "table_view.save_failed");
        if let Some(old) = writer.write(Write { path, text, seq, out, log, event, context })
            && let Out::Local(_) = old.out
        {
            self.table_view.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The writer's answer: a failure is said, and the text is still to be written unless a
    /// newer one was sent since.
    pub(super) fn on_table_view_saved(&mut self, s: Saved) {
        if let Err(e) = s.result {
            if s.seq == self.table_view.seq {
                self.table_view.dirty = true;
            }
            let error = self.reason_text(&fault_reason(&Fault::io_at(&e, &s.path)));
            self.flash(Notice::new(Msg::TableViewSaveFailed { error }, Level::Error));
        }
    }

    /// Write what changed now and wait (at most [`QUIT_FLUSH`]) until the writer is done
    /// (quitting). Headless, its answers are handed to the app.
    pub fn flush_table_view(&mut self) {
        self.flush_table_view_within(QUIT_FLUSH);
    }

    /// [`App::flush_table_view`], waiting at most `wait` for the writer and for each of its
    /// answers: whether they all came in time (always, without a writer). The tests wait as long
    /// as a write takes, so that a slow disk is never read as a write that did not happen.
    pub fn flush_table_view_within(&mut self, wait: Duration) -> bool {
        self.table_view_send();
        let mut done = match &self.table_view.writer {
            Some(w) => {
                let (tx, rx) = mpsc::channel();
                w.flush(tx);
                rx.recv_timeout(wait).is_ok()
            }
            None => true,
        };
        while self.table_view.pending.load(Ordering::SeqCst) > 0 {
            let Some((_, rx)) = &self.table_view.local else { break };
            let Ok(ev) = rx.recv_timeout(wait) else {
                done = false;
                break;
            };
            self.table_view.pending.fetch_sub(1, Ordering::SeqCst);
            self.on_app_event(ev);
        }
        done
    }
}
