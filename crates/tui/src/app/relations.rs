//! The Relations tab ([`TabKind::Relations`]): a starting table and its links to the tables
//! one link away, in both directions, read from the keys its profile's metadata session read
//! (`DbCommand::LoadKeys`, at connect and on a refresh) through `datarig_core::relations`.
//! Opening one sends nothing to the server when those keys are read; `r` reads them again.
//!
//! It opens from the explorer (`E` on a table or view; on a schema, a list of its tables, the
//! most linked first), the grid (`E`: the table tab's table, or the table a result's column
//! comes from), the editor (`Space e r`: the table under its cursor; `q` goes back to it) or
//! with `:relations [schema.table]` (`:erd`). It is bound to its profile and
//! database: what it shows follows that connection's keys, so an answer of another database
//! or of an earlier connection never reaches it. It shows the links as cards and lines
//! ([`boxes`]), or as a list while there are none to draw. `Enter` starts again from the
//! focused table, `Backspace` and `[` go back to the earlier start, `]` forward again.

use super::chooser::{Chooser, ChooserPurpose};
use super::explorer::RowKind;
use super::tabs::{RelationsTab, TableRef};
use super::*;
use datarig_core::driver::ColumnOrigin;
use datarig_core::driver::keys::{KeyCatalog, LinkState, LinkTarget, Links};
use datarig_core::relations::{self, Graph, Node, Stub};
use std::cell::Cell;

pub mod boxes;
pub mod export;
pub mod flow;
pub mod layout;
pub mod shimmer;
#[cfg(test)]
mod tests;

thread_local! {
    /// Relations graphs built on this thread since the last [`take_graph_builds`].
    static GRAPH_BUILDS: Cell<u64> = const { Cell::new(0) };
    /// Relations views laid out on this thread since the last [`take_layout_builds`].
    static LAYOUT_BUILDS: Cell<u64> = const { Cell::new(0) };
}

/// Relations views laid out on this thread since the last call: a frame that shows the same
/// view as the one before lays out none.
pub fn take_layout_builds() -> u64 {
    LAYOUT_BUILDS.with(|b| b.replace(0))
}

/// One more view laid out.
pub(super) fn count_layout_build() {
    LAYOUT_BUILDS.with(|b| b.set(b.get() + 1));
}

/// Relations graphs built on this thread since the last call: a read of the keys builds one,
/// once, whatever the frames and keys after it.
pub fn take_graph_builds() -> u64 {
    GRAPH_BUILDS.with(|b| b.replace(0))
}

/// The graph of `k`'s links ([`Keys::graph`] keeps it for the read).
pub(super) fn build_graph(k: &KeyCatalog) -> Option<Graph> {
    GRAPH_BUILDS.with(|b| b.set(b.get() + 1));
    relations::build(k)
}

/// What the keys of the Relations tab do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationsAction {
    /// `E`: a Relations tab of the explorer's table or schema, or of the grid's table.
    Open,
    /// The Relations tab of the table the editor's cursor is on.
    AtCursor,
    /// The next or previous card of the focused card's lane (a link, while they are a list).
    Down,
    Up,
    /// The lane on the left or the right.
    Left,
    Right,
    /// The first or last card of the lane.
    First,
    Last,
    /// The card half a page down or up the lane.
    HalfDown,
    HalfUp,
    /// Start again from the focused card's table (the selected link's, in a list).
    Start,
    /// Back to the earlier start.
    Back,
    /// Forward to the start gone back from.
    Forward,
    /// The next density: every column, keys only, table names.
    Density,
    /// The focused table's rows in a table tab.
    Table,
    /// The focused table's DDL in a DDL tab.
    Ddl,
    /// Copy the focused line's join condition.
    CopyJoin,
    /// The focused line in full.
    Details,
    /// The notes on what the lines say and what the keys cannot tell, in full.
    Notes,
    /// Move the view left or right.
    PanLeft,
    PanRight,
    /// Search the tables and columns of the keys; start at a hit.
    Search,
    /// Start at the next or previous hit of the last search.
    NextHit,
    PrevHit,
    /// Export the links as Mermaid or D2.
    Export,
    /// Read the keys again.
    Read,
    /// Back to the editor the tab was opened from, else to the explorer.
    Leave,
    /// `g d` in the grid: the row the cell's foreign key references, in a table tab.
    Referenced,
    /// `g r` in the grid: the rows that reference the cursor's row, in a table tab.
    Referencing,
    /// `K` in the grid: a peek below the row at the rows a key links.
    Peek,
    /// Close the peek.
    PeekClose,
    /// Read the peek again.
    PeekRead,
}

/// Where a Relations tab is: what its profile's connection and keys allow it to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationsState {
    /// Not read, and nothing reads it: `r` does.
    NotRead,
    /// Its profile is not connected, and nothing connects it: `r` does.
    NotConnected,
    /// The connection does not read the links between tables.
    Unsupported,
    /// Waiting for its profile to connect.
    Connecting,
    /// Its keys are being read.
    Reading,
    /// Read: the links of the starting table.
    Shown,
    /// The last read gave up on another session's lock.
    Locked,
    /// Why the keys (or the connection) could not be read.
    Failed(String),
}

/// One link of the starting table, as a line of the tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkLine {
    /// The starting table references the other end (else the other end references it).
    pub outgoing: bool,
    /// The other end, when it is a table of the keys read.
    pub other: Option<TableRef>,
    /// The other end as the line names it.
    pub name: String,
    /// The referencing columns and the referenced ones, in the link's order.
    pub columns: String,
}

/// What a Relations tab shows once its keys are read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelationsView {
    pub lines: Vec<LinkLine>,
    /// The starting table is not among the tables read.
    pub missing: bool,
    /// The starting table is a view.
    pub view: bool,
    /// The keys hold only the tables the user may see: links from the others are not known.
    pub hidden_links: bool,
    /// A link is checked only on the writes of a session with checks on: rows written while
    /// they were off are not checked again.
    pub unchecked_rows: bool,
}

/// A line of a table's Referenced By group in the explorer ([`referenced_by`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Referrer {
    /// A link into the table: from `table` (itself for a self-reference) through its
    /// `columns`, by the constraint `name` when the engine names it.
    Link { table: TableRef, columns: Vec<String>, name: Option<String> },
    /// The keys are not read yet (or were read before the table was there).
    NotRead,
    /// The keys could not be read.
    Failed,
    /// The keys were read without the links between tables.
    NoLinks,
    /// The keys hold only the tables the user can see: links from the others are not known.
    Unseen,
}

/// The lines of the Referenced By group of table `schema.name` from `keys`: every link into it
/// (partitions folded into their table), by the referencing table then the constraint, and
/// what the keys cannot tell, never an empty list for links not known.
pub fn referenced_by(keys: &Keys, schema: &str, name: &str) -> Vec<Referrer> {
    let k = match keys {
        Keys::Unknown => return vec![Referrer::NotRead],
        Keys::Failed(_) => return vec![Referrer::Failed],
        Keys::Loaded(k, _) => k,
    };
    let (Links::Read(links), Some(g)) = (k.links(), keys.graph()) else { return vec![Referrer::NoLinks] };
    let Some(id) = k.table_id(schema, name) else { return vec![Referrer::NotRead] };
    let mut found: Vec<(&str, &str, Option<&String>, Vec<String>)> = g
        .incoming(g.node_of(id))
        .iter()
        .filter_map(|&e| {
            let Node::Table(from) = g.edges()[e].from else { return None };
            let t = k.table(from)?;
            let link = &links[g.edges()[e].link];
            Some((t.schema.as_str(), t.name.as_str(), link.name.as_ref(), column_list(k, link.table, &link.columns)))
        })
        .collect();
    found.sort();
    let mut lines: Vec<Referrer> = found
        .into_iter()
        .map(|(schema, table, name, columns)| Referrer::Link {
            table: TableRef { schema: schema.to_string(), name: table.to_string() },
            columns,
            name: name.cloned(),
        })
        .collect();
    if !k.every_table() {
        lines.push(Referrer::Unseen);
    }
    lines
}

/// How a line of the tab's body is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Heading,
    Note,
    Warning,
    Error,
    Selected,
}

impl App {
    /// The active tab is a Relations tab (drawn in the place of the editor and results).
    pub fn relations_shown(&self) -> bool {
        !self.tabs.is_empty() && self.tab().is_relations()
    }

    /// Where Relations tab `t` is, from its profile's connection and the keys of its database.
    pub fn relations_state(&self, t: &Tab) -> RelationsState {
        let Some(id) = t.profile else { return RelationsState::NotRead };
        match self.conns.state(id) {
            NodeState::Connecting => return RelationsState::Connecting,
            NodeState::Disconnected => return RelationsState::NotConnected,
            NodeState::Failed => {
                let why = self.conns.get(id).and_then(|c| c.error.as_ref()).map(|n| self.i18n.msg(&n.msg).to_string());
                return RelationsState::Failed(why.unwrap_or_default());
            }
            NodeState::Connected => {}
        }
        let reads = self.conns.get(id).and_then(|c| c.meta.as_ref()).is_some_and(|s| s.caps.key_metadata);
        let (keys, read, open) = match self.other_database(t) {
            None => self.conns.get(id).map_or((&Keys::Unknown, KeysRead::default(), false), |c| {
                (&c.keys, c.keys_read.clone(), c.meta.is_some())
            }),
            Some(db) => self.conns.aux(id, db).map_or((&Keys::Unknown, KeysRead::default(), false), |a| {
                (&a.keys, a.keys_read.clone(), a.session.is_some())
            }),
        };
        match keys {
            Keys::Loaded(k, _) if matches!(k.links(), Links::NotRead) => RelationsState::Unsupported,
            Keys::Loaded(..) => RelationsState::Shown,
            Keys::Failed(_) if read.locked => RelationsState::Locked,
            Keys::Failed(e) => RelationsState::Failed(e.clone()),
            Keys::Unknown if !reads => RelationsState::Unsupported,
            Keys::Unknown if open => RelationsState::Reading,
            Keys::Unknown => RelationsState::NotRead,
        }
    }

    /// The links of Relations tab `t`'s starting table, once its keys are read with links.
    pub fn relations_view(&self, t: &Tab) -> Option<RelationsView> {
        let r = t.doc.relations.as_ref()?;
        let keys = self.tab_keys(t);
        let k = keys.catalog()?;
        let Links::Read(links) = k.links() else { return None };
        let graph = keys.graph()?;
        let mut v = RelationsView {
            hidden_links: !k.every_table(),
            unchecked_rows: links.iter().any(|l| matches!(l.state, LinkState::CheckedOnWrite | LinkState::Declared)),
            ..RelationsView::default()
        };
        // Where names ignore case (SQL Server's default collations), a start written in another
        // case (a name typed in a statement) is the one table spelt so, never one of several.
        let start = k.table_id(&r.start.schema, &r.start.name).or_else(|| {
            // The profile's engine: a Relations tab has no session of its own.
            if !self.tab_language(t.id).sql_dialect().is_some_and(|d| d.names_ignore_case()) {
                return None;
            }
            let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
            let mut found = k
                .tables()
                .filter(|(_, x)| same(&x.schema, &r.start.schema) && same(&x.name, &r.start.name))
                .map(|(id, _)| id);
            match (found.next(), found.next()) {
                (Some(id), None) => Some(id),
                _ => None,
            }
        });
        let Some(id) = start else {
            v.missing = true;
            return Some(v);
        };
        v.view = k.table(id).is_some_and(|t| t.view);
        let n = graph.neighbourhood(id);
        let edges = n.outgoing.iter().map(|e| (true, *e)).chain(n.incoming.iter().map(|e| (false, *e)));
        for (outgoing, e) in edges {
            let edge = &graph.edges()[e];
            let link = &links[edge.link];
            let end = if outgoing { edge.to } else { edge.from };
            let (other, name) = match end {
                Node::Table(tid) => match k.table(tid) {
                    Some(t) => {
                        let other = TableRef { schema: t.schema.clone(), name: t.name.clone() };
                        (Some(other.clone()), other.label())
                    }
                    None => (None, self.i18n.label(Label::RelationsUnseen).to_string()),
                },
                Node::Stub(s) => (None, self.stub_name(graph.stub(s))),
            };
            let referencing = column_names(k, link.table, &link.columns);
            let referenced = match &link.target {
                LinkTarget::Id { table, columns } => column_names(k, *table, columns),
                LinkTarget::Named { columns, .. } => columns.join(", "),
            };
            v.lines.push(LinkLine { outgoing, other, name, columns: format!("{referencing} → {referenced}") });
        }
        Some(v)
    }

    /// A table a link names that the keys do not hold, in words.
    fn stub_name(&self, stub: Option<&Stub>) -> String {
        let msg = match stub {
            Some(Stub::Missing { schema, table }) => Msg::RelationsMissingTarget { name: format!("{schema}.{table}") },
            Some(Stub::MissingOrUnseen { schema, table }) => {
                Msg::RelationsMissingOrUnseen { name: format!("{schema}.{table}") }
            }
            Some(Stub::Unseen { .. }) | None => Msg::Label(Label::RelationsUnseen),
        };
        self.i18n.msg(&msg).to_string()
    }

    /// The body of the active Relations tab, line by line: the start, what the tab waits for
    /// or why it shows nothing, the notes on what the keys cannot tell, then the links (the
    /// selected one marked).
    pub fn relations_lines(&self) -> Vec<(String, Tone)> {
        let t = self.tab();
        let Some(r) = t.doc.relations.as_ref() else { return Vec::new() };
        let key = self.key_for(Action::Relations(RelationsAction::Read), Ctx::Relations);
        let name = match self.other_database(t) {
            Some(db) => format!("{db}.{}", r.start.label()),
            None => r.start.label(),
        };
        let say = |m: Msg| self.i18n.msg(&m).to_string();
        let mut start = say(Msg::RelationsStart { name: name.clone() });
        let state = self.relations_state(t);
        let (note, tone) = match &state {
            RelationsState::Shown => (None, Tone::Plain),
            RelationsState::NotRead => (Some(Msg::RelationsStateNotRead { key: key.clone() }), Tone::Note),
            RelationsState::NotConnected => {
                let profile = t.profile.and_then(|id| self.profile(id)).map(|p| p.name.clone()).unwrap_or_default();
                (Some(Msg::RelationsStateNotConnected { name: profile, key: key.clone() }), Tone::Note)
            }
            RelationsState::Unsupported => (Some(Msg::Label(Label::RelationsStateUnsupported)), Tone::Note),
            RelationsState::Connecting => (Some(Msg::Label(Label::RelationsStateConnecting)), Tone::Note),
            RelationsState::Reading => (Some(Msg::Label(Label::RelationsStateReading)), Tone::Note),
            RelationsState::Locked => (Some(Msg::RelationsStateLocked { key: key.clone() }), Tone::Warning),
            RelationsState::Failed(error) => {
                (Some(Msg::RelationsStateFailed { error: error.clone(), key: key.clone() }), Tone::Error)
            }
        };
        let view = (state == RelationsState::Shown).then(|| self.relations_view(t)).flatten();
        if let Some(at) = self.relations_read_at(t).filter(|_| view.is_some()) {
            start = format!("{start} · {}", say(Msg::RelationsReadAt { time: at, key: key.clone() }));
        }
        let mut out = vec![(start, Tone::Heading)];
        if let Some(m) = note {
            out.push((say(m), tone));
        }
        let Some(v) = view else { return out };
        if v.missing {
            out.push((say(Msg::RelationsMissing { name }), Tone::Warning));
            return out;
        }
        if v.hidden_links {
            out.push((say(Msg::Label(Label::RelationsHiddenLinks)), Tone::Note));
        }
        if v.unchecked_rows {
            out.push((say(Msg::Label(Label::RelationsUncheckedRows)), Tone::Note));
        }
        out.push((String::new(), Tone::Plain));
        if v.lines.is_empty() {
            let l = if v.view { Label::RelationsView } else { Label::RelationsNone };
            out.push((say(Msg::Label(l)), Tone::Note));
            return out;
        }
        let width = v.lines.iter().map(|l| crate::text::width(&l.name)).max().unwrap_or(0);
        for (outgoing, heading) in [(true, Label::RelationsReferences), (false, Label::RelationsReferencedBy)] {
            let mut lines = v.lines.iter().enumerate().filter(|(_, l)| l.outgoing == outgoing).peekable();
            if lines.peek().is_none() {
                continue;
            }
            out.push((say(Msg::Label(heading)), Tone::Heading));
            for (i, l) in lines {
                let pad = " ".repeat(width.saturating_sub(crate::text::width(&l.name)));
                let selected = i == r.cursor.min(v.lines.len() - 1);
                let mark = if selected { "›" } else { " " };
                let tone = if selected { Tone::Selected } else { Tone::Plain };
                out.push((format!("{mark} {}{pad}  {}", l.name, l.columns), tone));
            }
        }
        out
    }

    /// The starting table of the active Relations tab (another database's with its name), for
    /// the status bar while the tab has the focus.
    pub fn relations_start_label(&self) -> Option<String> {
        let t = self.tab();
        let r = t.doc.relations.as_ref().filter(|_| self.relations_shown())?;
        Some(match self.other_database(t) {
            Some(db) => format!("{db}.{}", r.start.label()),
            None => r.start.label(),
        })
    }

    /// When the keys Relations tab `t` shows were read (`14:03`).
    pub(super) fn relations_read_at(&self, t: &Tab) -> Option<String> {
        let id = t.profile?;
        match self.other_database(t) {
            None => self.conns.get(id)?.keys_read.at.clone(),
            Some(db) => self.conns.aux(id, db)?.keys_read.at.clone(),
        }
    }

    /// What a key of the Relations tab does.
    pub(super) fn relations_action(&mut self, a: RelationsAction) {
        match a {
            RelationsAction::Referenced => return self.follow_key(super::follow_key::Way::Referenced),
            RelationsAction::Referencing => return self.follow_key(super::follow_key::Way::Referencing),
            RelationsAction::Peek => return self.peek_key(),
            // Only while a peek has the keys (`App::peek_action`).
            RelationsAction::PeekClose | RelationsAction::PeekRead => return,
            RelationsAction::AtCursor => return self.editor_relations(),
            _ => {}
        }
        if a == RelationsAction::Open {
            return match self.focus {
                Focus::Tree => self.explorer_relations(),
                _ => self.grid_relations(),
            };
        }
        if !self.relations_shown() {
            return;
        }
        if a == RelationsAction::Read {
            return self.relations_read();
        }
        if a == RelationsAction::Export {
            return self.open_relations_export();
        }
        if a == RelationsAction::Leave {
            let from = self.tab().doc.relations.as_ref().and_then(|r| r.from);
            if let Some(from) = from.filter(|f| self.tabs.position(*f).is_some()) {
                self.switch_tab(|m| m.position(from).is_some_and(|i| m.activate(i)));
                self.focus = Focus::Editor;
                self.fix_focus();
                return;
            }
            // A hidden explorer shows again when it takes the focus.
            self.focus = Focus::Tree;
            return;
        }
        if self.relations_boxes_action(a) {
            return;
        }
        let view = self.relations_view(self.tab());
        let lines = view.map(|v| v.lines).unwrap_or_default();
        let Some(r) = self.tab_mut().doc.relations.as_mut() else { return };
        let last = lines.len().saturating_sub(1);
        let refused = match a {
            RelationsAction::Down => {
                r.cursor = (r.cursor + 1).min(last);
                None
            }
            RelationsAction::Up => {
                r.cursor = r.cursor.min(last).saturating_sub(1);
                None
            }
            RelationsAction::Start => match lines.get(r.cursor.min(last)).map(|l| &l.other) {
                // Shown only once read: a key pressed before that does nothing.
                None => None,
                Some(Some(other)) if *other == r.start => None,
                Some(Some(other)) => {
                    r.back.push(std::mem::replace(&mut r.start, other.clone()));
                    r.forward.clear();
                    r.restart();
                    None
                }
                Some(None) => Some(Label::RelationsNotATable),
            },
            RelationsAction::Back => r.back.pop().map_or(Some(Label::RelationsNoBack), |earlier| {
                r.forward.push(std::mem::replace(&mut r.start, earlier));
                r.restart();
                None
            }),
            RelationsAction::Forward => r.forward.pop().map_or(Some(Label::RelationsNoForward), |later| {
                r.back.push(std::mem::replace(&mut r.start, later));
                r.restart();
                None
            }),
            // The view's own: a list has none of them.
            _ => None,
        };
        if let Some(l) = refused {
            self.flash(Notice::new(l, Level::Info));
        }
    }

    /// `r`: read the keys of the active Relations tab's database again (the explorer's refresh
    /// reads the same); a profile that is not connected connects first, and its keys come with
    /// the connection.
    fn relations_read(&mut self) {
        let t = self.tab();
        let Some(id) = t.profile else {
            return self.flash(Notice::new(Label::RelationsNoConnection, Level::Warning));
        };
        let database = self.other_database(t).map(str::to_string);
        if !self.conns.is_connected(id) {
            let tab = t.id;
            return self.relations_connect(id, tab);
        }
        self.reload_keys_in(id, database.as_deref());
    }

    /// Read the keys of profile `id`'s database `db` (`None`: its own) again; another
    /// database's session opens first when it is closed.
    pub(super) fn reload_keys_in(&mut self, id: ProfileId, db: Option<&str>) {
        let Some(db) = db else { return self.reload_keys(id) };
        // A session that opens now reads the keys by itself.
        let open = self.conns.aux(id, db).is_some_and(|a| a.session.is_some());
        if let Some(a) = self.conns.aux_mut(id, db) {
            a.keys = Keys::Unknown;
        }
        self.ensure_aux(id, db);
        if open && let Some(s) = self.conns.aux(id, db).and_then(|a| a.session.as_ref()) {
            s.send(DbCommand::LoadKeys);
        }
    }

    /// Connect profile `id` for Relations tab `tab`: its keys are read once it is connected
    /// ([`App::relations_connected`]).
    fn relations_connect(&mut self, id: ProfileId, tab: TabId) {
        if let Some(r) = self.tabs.get_mut(tab).and_then(|t| t.doc.relations.as_mut()) {
            r.read_on_connect = true;
        }
        if self.conns.state(id) != NodeState::Connecting {
            self.connect(id);
        }
    }

    /// Profile `id` connected: its Relations tabs that waited for it read their keys. The
    /// profile's own come with the connection; another database's session opens, and reads
    /// them as it opens.
    pub(super) fn relations_connected(&mut self, id: ProfileId) {
        let waiting: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|t| t.profile == Some(id) && t.doc.relations.as_ref().is_some_and(|r| r.read_on_connect))
            .map(|t| t.id)
            .collect();
        for tab in waiting {
            let Some(t) = self.tabs.get(tab) else { continue };
            let database = self.other_database(t).map(str::to_string);
            if let Some(r) = self.tabs.get_mut(tab).and_then(|t| t.doc.relations.as_mut()) {
                r.read_on_connect = false;
            }
            if let Some(db) = database {
                self.ensure_aux(id, &db);
            }
        }
    }

    /// A Relations tab of profile `id` in `database` (`None`: the profile's own) starting from
    /// `start`: an open one of the same profile, database and start becomes active, else a new
    /// one opens. The tab takes the focus. Nothing is sent when the keys are read: a profile
    /// that is not connected connects, a database whose keys are not read opens its session.
    pub(super) fn open_relations(&mut self, id: ProfileId, database: Option<String>, start: TableRef) {
        let context = self.session_context(id, database, None);
        let open = self.tabs.iter().find(|t| {
            t.profile == Some(id)
                && t.context.database == context.database
                && t.doc.relations.as_ref().is_some_and(|r| r.start == start)
        });
        if let Some(t) = open.map(|t| t.id) {
            self.switch_tab(|m| m.position(t).is_some_and(|i| m.activate(i)));
        } else {
            self.leave_tab();
            let tab = self.tabs.open(TabKind::Relations, Some(id), Editor::read_only(""));
            if let Some(t) = self.tabs.get_mut(tab) {
                t.doc.relations = Some(RelationsTab::new(start));
                t.doc.written = true;
                t.context = context;
            }
            self.entered_tab();
        }
        // Opened from an editor, the caller says so after this.
        if let Some(r) = self.tab_mut().doc.relations.as_mut() {
            r.from = None;
        }
        self.focus = Focus::Results;
        self.fix_focus();
        if !self.conns.is_connected(id) {
            let tab = self.tab().id;
            return self.relations_connect(id, tab);
        }
        if let Some(db) = self.other_database(self.tab()).map(str::to_string)
            && !matches!(self.conns.keys_in(Some(id), Some(&db)), Keys::Loaded(..))
        {
            self.ensure_aux(id, &db);
        }
    }

    /// `E` in the explorer: the Relations tab of the table or view under the cursor (or the
    /// one a line of its structure belongs to, but the table a line of Referenced By names); on
    /// a schema, a list of its tables to start from.
    fn explorer_relations(&mut self) {
        use crate::widgets::tree::Node as N;
        let Some(row) = self.explorer_row() else { return };
        let (id, database, node) = match row.kind {
            RowKind::Node(id, n) => (id, None, n),
            RowKind::AuxNode(id, db, n) => (id, Some(db), n),
            _ => return self.flash(Notice::new(Label::RelationsNoObject, Level::Info)),
        };
        let tree = match database.as_deref() {
            None => self.conns.get(id).map(|c| &c.tree),
            Some(db) => self.conns.aux(id, db).map(|a| &a.tree),
        };
        let Some(tree) = tree else { return };
        // A line of a table's Referenced By: the table that references it.
        let keys = self.conns.keys_in(Some(id), database.as_deref());
        if let Some(start) = super::explorer::referrer_of(tree, keys, node) {
            return self.open_relations(id, database, start);
        }
        let object = match node {
            N::Object(i, g, j)
            | N::Column(i, g, j, _)
            | N::NoColumns(i, g, j)
            | N::StructNote(i, g, j)
            | N::StructGroup(i, g, j, _)
            | N::StructItem(i, g, j, ..)
            | N::StructDetail(i, g, j, ..)
            | N::StructColumns(i, g, j, ..)
            | N::StructColumn(i, g, j, ..) => tree.object_name(i, g, j),
            N::Schema(_) | N::Group(..) => {
                if let Some(schema) = tree.schema_of(node).map(str::to_string) {
                    self.relations_pick(id, database, &schema);
                }
                return;
            }
            N::Routines(..)
            | N::Routine(..)
            | N::ExtensionRoutines(..)
            | N::ChangingRoutines(..)
            | N::RoutinesError(_) => None,
            N::Changing(..) | N::Loading(_) | N::Empty(_) | N::Error(_) => None,
        };
        match object {
            Some((schema, name)) => self.open_relations(id, database, TableRef { schema, name }),
            None => self.flash(Notice::new(Label::RelationsNoObject, Level::Info)),
        }
    }

    /// The tables of `schema` of profile `id` in `database` to start a Relations tab from, the
    /// most linked first; said instead when its keys are not read.
    fn relations_pick(&mut self, id: ProfileId, database: Option<String>, schema: &str) {
        let key = self.key_for(Action::Relations(RelationsAction::Read), Ctx::Relations);
        let keys = self.conns.keys_in(Some(id), database.as_deref());
        let items = match keys {
            Keys::Loaded(k, _) => match keys.graph() {
                Some(g) => pick_items(k, g, schema),
                None => return self.flash(Notice::new(Label::RelationsStateUnsupported, Level::Info)),
            },
            Keys::Failed(error) => {
                let error = error.clone();
                return self.flash(Notice::new(Msg::RelationsStateFailed { error, key }, Level::Warning));
            }
            Keys::Unknown => return self.flash(Notice::new(Label::RelationsNotYet, Level::Info)),
        };
        if items.is_empty() {
            return self.flash(Notice::new(Msg::RelationsPickEmpty { schema: schema.to_string() }, Level::Info));
        }
        let items = items
            .into_iter()
            .map(|(name, count)| {
                let text = self.i18n.msg(&Msg::RelationsPickItem { name: name.clone(), count }).to_string();
                (Some(name), text)
            })
            .collect();
        self.overlays.push(Overlay::Chooser(Chooser {
            title: Label::RelationsPickTitle,
            items,
            selected: 0,
            filter: TextInput::default(),
            filtering: false,
            scroll: 0,
            list: Default::default(),
            hover: None,
            press: Default::default(),
            purpose: ChooserPurpose::RelationsStart { profile: id, database, schema: schema.to_string() },
        }));
    }

    /// `E` in the grid: the Relations tab of the table tab's table, or of the table the cursor's
    /// column of a result comes from (said when the grid does not know it).
    fn grid_relations(&mut self) {
        let t = self.tab();
        let Some(id) = t.profile else {
            return self.flash(Notice::new(Label::RelationsNoConnection, Level::Warning));
        };
        let database = t.context.database.clone();
        if let Some(table) = t.doc.table.clone() {
            return self.open_relations(id, database, table);
        }
        let origin = match &t.results {
            Results::Rows(rs) => rs.columns.get(t.grid.col).and_then(|c| c.meta.origin.clone()),
            _ => None,
        };
        let table = match origin {
            Some(ColumnOrigin::Named { schema, table, .. }) => Some(TableRef { schema, name: table }),
            Some(ColumnOrigin::Pg { table, .. }) => self
                .tab_keys(t)
                .catalog()
                .and_then(|k| k.table(table))
                .map(|k| TableRef { schema: k.schema.clone(), name: k.name.clone() }),
            None => None,
        };
        match table {
            Some(table) => self.open_relations(id, database, table),
            None => self.flash(Notice::new(Label::RelationsNoOrigin, Level::Info)),
        }
    }

    /// `:relations [schema.table]` (`:erd`): with a name, that table on the active tab's
    /// profile and database (its schema when the name has none); without one, the explorer's
    /// table or schema when the explorer has the focus, the table under the editor's cursor
    /// when the editor has it and its cursor is on one, else the table tab's table, else a list
    /// of the tables of the tab's schema.
    pub(super) fn relations_command(&mut self, name: &str) -> Result<(), Notice> {
        if name.is_empty() && self.focus == Focus::Tree && self.explorer_row().is_some() {
            self.explorer_relations();
            return Ok(());
        }
        if name.is_empty()
            && self.focus == Focus::Editor
            && let Ok(e) = self.editor_table()
        {
            self.open_editor_table(e);
            return Ok(());
        }
        let t = self.tab();
        let Some(id) = t.profile.filter(|_| !self.tabs.is_empty()) else {
            return Err(Notice::new(Label::RelationsNoConnection, Level::Error));
        };
        let database = t.context.database.clone();
        let schema = t.context.schema.clone().or_else(|| self.tab_path(t).into_iter().next());
        if name.is_empty() {
            if let Some(table) = t.doc.table.clone() {
                self.open_relations(id, database, table);
                return Ok(());
            }
            let Some(schema) = schema else { return Err(Notice::new(Label::RelationsCommandUsage, Level::Error)) };
            self.relations_pick(id, database, &schema);
            return Ok(());
        }
        // Written as SQL writes names in the tab's dialect: each part unquoted.
        let usage = || Notice::new(Label::RelationsCommandUsage, Level::Error);
        let Some(d) = self.tab_dialect(t.id) else { return Err(usage()) };
        let (schema, table) = match d.name_parts(name).as_deref() {
            Some([s, t]) => (s.clone(), t.clone()),
            Some([t]) => (schema.ok_or_else(usage)?, t.clone()),
            _ => return Err(usage()),
        };
        // Spelt as the keys spell it, when they are read.
        let start = match self.tab_keys(t).catalog() {
            Some(k) => {
                let found = k.table_id(&schema, &table).and_then(|i| k.table(i));
                let k = found.ok_or_else(|| {
                    Notice::new(Msg::RelationsNoSuchTable { name: format!("{schema}.{table}") }, Level::Error)
                })?;
                TableRef { schema: k.schema.clone(), name: k.name.clone() }
            }
            None => TableRef { schema, name: table },
        };
        self.open_relations(id, database, start);
        Ok(())
    }
}

/// The names of columns `columns` of table `table` (a number the keys do not hold as `#n`).
fn column_names(k: &KeyCatalog, table: u32, columns: &[i16]) -> String {
    column_list(k, table, columns).join(", ")
}

/// [`column_names`], one by one.
fn column_list(k: &KeyCatalog, table: u32, columns: &[i16]) -> Vec<String> {
    let t = k.table(table);
    let name = |n: &i16| t.and_then(|t| t.columns.get(n)).map_or_else(|| format!("#{n}"), |c| c.name.clone());
    columns.iter().map(name).collect()
}

/// The tables of `schema` (partitions folded into their table) with how many links each has,
/// the most linked first, then by name.
fn pick_items(k: &KeyCatalog, g: &Graph, schema: &str) -> Vec<(String, u64)> {
    let mut items: Vec<(String, u64)> = k
        .tables()
        .filter(|(_, t)| t.partition_of.is_none() && k.names().same_table(&t.schema, schema))
        .map(|(id, t)| {
            let node = g.node_of(id);
            let incoming = g.incoming(node).iter().filter(|e| g.edges()[**e].from != node).count();
            (t.name.clone(), (g.outgoing(node).len() + incoming) as u64)
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items
}

/// The table under the editor's cursor, found for a Relations tab: the tab's profile, the
/// database to open it in (as [`App::open_relations`] takes it) and the table as the keys spell
/// it (as written while they are not read).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorTable {
    pub profile: ProfileId,
    pub database: Option<String>,
    pub table: TableRef,
}

/// Why no Relations tab opens from the editor's cursor: the few words a menu shows next to its
/// entry, and what choosing it says.
pub type NoTable = Box<(Label, Notice)>;

impl App {
    /// The table the active editor's cursor is on ([`datarig_core::sql::complete::name_at`]),
    /// on the tab's profile and database; or why there is none.
    pub(super) fn editor_table(&mut self) -> Result<EditorTable, NoTable> {
        use datarig_core::sql::complete::name_at;
        let not_connected =
            || Box::new((Label::MenuOffNotConnected, Notice::new(Label::RelationsNoConnection, Level::Warning)));
        if self.tabs.is_empty() || !(self.tab().is_query() || self.tab().is_ddl()) {
            return Err(not_connected());
        }
        let Some(profile) = self.tab().profile else { return Err(not_connected()) };
        let Some(d) = self.tab_dialect(self.tab().id) else { return Err(not_connected()) };
        // In Insert mode the cursor sits after the word just typed.
        let typing = self.tab().editor.mode == crate::widgets::editor::Mode::Insert;
        let (_, text, state, c) = self.tab_mut().editor.completion_context();
        let at = name_at(d, &text, state, c, typing);
        let t = self.tab();
        let own = t.context.database.clone().unwrap_or_else(|| self.own_database(profile));
        let path = self.tab_path(t);
        let (other, table) = find_editor_table(d, at, self.tab_keys(t).catalog(), &path, &own)?;
        Ok(EditorTable { profile, database: other.or_else(|| t.context.database.clone()), table })
    }

    /// How the editor's menu names table `e`: alone in the tab's own schema (a DDL tab's: its
    /// object's), else with its schema, and with its database when that is another than the
    /// tab's.
    pub(super) fn editor_table_label(&self, e: &EditorTable) -> String {
        let t = self.tab();
        let TableRef { schema, name } = &e.table;
        if let Some(db) = e.database.as_ref().filter(|_| e.database != t.context.database) {
            return format!("{db}.{schema}.{name}");
        }
        let object = t.doc.ddl.as_ref().and_then(|d| ddl_schema(&d.object));
        let own = match object.or(self.tab_path(t).first().map(String::as_str)) {
            Some(s) => s == schema,
            None => self.tab_dialect(t.id).and_then(|d| d.file_schema()) == Some(schema.as_str()),
        };
        if own { name.clone() } else { format!("{schema}.{name}") }
    }

    /// `Space e r` and the editor menu's entry: the Relations tab of the table under the
    /// cursor, or why there is none.
    fn editor_relations(&mut self) {
        match self.editor_table() {
            Ok(e) => self.open_editor_table(e),
            Err(no) => self.flash(no.1),
        }
    }

    /// The Relations tab of `e`, which goes back to the active tab's editor when it leaves.
    fn open_editor_table(&mut self, e: EditorTable) {
        let from = self.tab().id;
        self.open_relations(e.profile, e.database, e.table);
        if let Some(r) = self.tab_mut().doc.relations.as_mut() {
            r.from = Some(from);
        }
    }
}

/// The schema DDL object `o` is in, when it is known.
fn ddl_schema(o: &datarig_core::driver::ddl::DdlObject) -> Option<&str> {
    use datarig_core::driver::ddl::DdlObject as O;
    match o {
        O::Relation { schema, .. }
        | O::Index { schema, .. }
        | O::Trigger { schema, .. }
        | O::TriggerFunction { schema, .. }
        | O::Routine { schema, .. } => Some(schema),
        O::Named { schema, .. } => schema.as_deref(),
    }
}

/// Where name `at` of a tab in dialect `d` leads: the table as `keys` spell it (as written
/// while they are not read), and on SQL Server the database it is in when that is not the tab's
/// own (`own`). An unqualified name is looked up along `path`; with no path, in the one schema
/// that has it.
fn find_editor_table(
    d: Dialect,
    at: datarig_core::sql::complete::NameAt,
    keys: Option<&KeyCatalog>,
    path: &[String],
    own: &str,
) -> Result<(Option<String>, TableRef), NoTable> {
    use datarig_core::sql::complete::NameAt;
    let said = |short: Label, m: Msg| -> NoTable { Box::new((short, Notice::new(m, Level::Info))) };
    let no_table =
        || -> NoTable { Box::new((Label::MenuOffNoTable, Notice::new(Label::RelationsEditorNoTable, Level::Info))) };
    let parts = match at {
        NameAt::Nothing => return Err(no_table()),
        NameAt::WithQuery(name) => return Err(said(Label::MenuOffWithQuery, Msg::RelationsEditorWithQuery { name })),
        NameAt::Ambiguous(name) => {
            return Err(said(Label::MenuOffSeveralTables, Msg::RelationsEditorAmbiguous { name }));
        }
        NameAt::Table(parts) => parts,
    };
    let name = parts.join(".");
    let others = d.names_other_databases();
    let ignore_case = d.names_ignore_case();
    let (database, schema, table) = match parts.as_slice() {
        [t] => (None, None, t.clone()),
        [s, t] => (None, Some(s.clone()), t.clone()),
        [db, s, t] if d.table_name_parts() >= 3 => (Some(db.clone()), Some(s.clone()), t.clone()),
        // A linked server's.
        p if others && p.len() <= d.table_name_parts() => {
            return Err(said(Label::MenuOffOtherServer, Msg::RelationsEditorOtherServer { name }));
        }
        _ => return Err(no_table()),
    };
    // SQL Server's `db..t`: the default schema.
    let schema = schema.filter(|s| !s.is_empty());
    if d.temp_schema().zip(schema.as_deref()).is_some_and(|(temp, s)| s.eq_ignore_ascii_case(temp)) {
        return Err(said(Label::MenuOffTemporaryTable, Msg::RelationsEditorTemporaryFile { name }));
    }
    if d.temp_name_prefix().is_some_and(|p| table.starts_with(p)) {
        return Err(said(Label::MenuOffTemporaryTable, Msg::RelationsEditorTemporary { name }));
    }
    if let Some(db) = database {
        let same = if ignore_case { db.eq_ignore_ascii_case(own) } else { db == own };
        match (same, others) {
            (true, _) => {}
            // Another database's keys are read when its Relations tab opens: it says what it finds.
            (false, true) => {
                let schema = schema.or_else(|| path.first().cloned()).ok_or_else(|| {
                    said(Label::MenuOffUnknownTable, Msg::RelationsNoSuchTable { name: name.clone() })
                })?;
                return Ok((Some(db), TableRef { schema, name: table }));
            }
            (false, false) => {
                return Err(said(Label::MenuOffOtherDatabase, Msg::RelationsEditorOtherDatabase { name }));
            }
        }
    }
    let Some(k) = keys else {
        // Not read: the tab opens and says why it shows nothing.
        let schema = schema.or_else(|| path.first().cloned()).or_else(|| d.file_schema().map(str::to_string));
        return match schema {
            Some(schema) => Ok((None, TableRef { schema, name: table })),
            None => Err(Box::new((Label::MenuOffKeysNotRead, Notice::new(Label::RelationsNotYet, Level::Info)))),
        };
    };
    let every = schema.is_none() && path.is_empty();
    let schemas: Vec<String> = match (schema, every) {
        (Some(s), _) => vec![s],
        (None, false) => path.to_vec(),
        (None, true) => {
            let mut all: Vec<String> = k.tables().map(|(_, t)| t.schema.clone()).collect();
            all.sort_unstable();
            all.dedup();
            all
        }
    };
    let mut found: Vec<u32> = match every {
        true => schemas.iter().filter_map(|s| k.table_id(s, &table)).collect(),
        false => schemas.iter().find_map(|s| k.table_id(s, &table)).into_iter().collect(),
    };
    // SQL Server's default collations ignore case: one table that matches so is the one.
    if found.is_empty() && ignore_case {
        found = k
            .tables()
            .filter(|(_, t)| {
                t.name.eq_ignore_ascii_case(&table)
                    && (every || schemas.iter().any(|s| t.schema.eq_ignore_ascii_case(s)))
            })
            .map(|(id, _)| id)
            .collect();
    }
    let tables: Vec<&datarig_core::driver::keys::TableKeys> = found.iter().filter_map(|id| k.table(*id)).collect();
    match tables.as_slice() {
        [t] => Ok((None, TableRef { schema: t.schema.clone(), name: t.name.clone() })),
        [] => Err(said(Label::MenuOffUnknownTable, Msg::RelationsNoSuchTable { name })),
        [first, rest @ ..] if rest.iter().all(|t| t.schema == first.schema) => {
            Err(said(Label::MenuOffSeveralTables, Msg::RelationsEditorCases { name }))
        }
        _ => Err(said(Label::MenuOffSeveralTables, Msg::RelationsEditorSchemas { name })),
    }
}
