//! `g d` and `g r` in the grid: from the cursor's row, a table tab of another table through a
//! foreign key, filtered to the rows the key joins to this one (#324).
//!
//! `g d` follows a key through the cursor's column to the table it references: the new tab's
//! filter is every column of the key's target equal to this row's value of the matching column,
//! in the key's order (a key of two columns gives `a = 1 AND b = 2`). `g r` goes the other way:
//! a key that references the row's table (picked when there are several), the new tab is of the
//! table that holds it, filtered to the key's columns equal to this row's values of the columns
//! it references (the primary key or another unique key). Several keys through the cell, or
//! several referencing the table: a chooser, each key with its table. A partition's row follows
//! its partitioned table's keys, and a partition referenced opens its partitioned table.
//!
//! The row's table is the table tab's own, else the table each result column comes from (as the
//! driver said it: PostgreSQL, MySQL and MariaDB per column, SQLite by the names it gives, SQL
//! Server only for a statement that reads one table). Every column of the key must be a column of
//! that one table in the result, once. The values are taken as the filter by value takes them
//! ([`super::filter_value::admit`]: a value shown otherwise than stored gives none) and written
//! by the query model ([`query::render`]) with the engine's literals, never spliced as text.
//!
//! Nothing opens, and the status line says why, when the row cannot be followed: no key through
//! the cell or none referencing the table, a column of no known table, a key column not in the
//! result (or in it twice), a key whose columns may compare otherwise than the columns they
//! reference (types the driver does not know to agree that way, and for `g r` another collation:
//! the filter would not find the rows the key joins), a NULL among the key's values, a new
//! row or a key column with a change not saved, keys not read yet (or failed, or locked by a
//! schema change not committed), a target the user cannot see or that does not exist, or a key
//! naming columns its target does not have.
//! The tab opens with [`App::open_table_filtered`]: an open tab of the same table with exactly
//! that filter is used again, else a new one; no other tab is ever changed. When its rows come
//! and there are none, the status line says so: the row the key points to was not found (`g d`:
//! a key not checked when the row was written), or no row references this one (`g r`).

use super::chooser::{Chooser, ChooserPurpose};
use super::menu::Off;
use super::table_query::{FIELD_CAP, column_kind, zoned};
use super::tabs::{ResultView, TableRef};
use super::*;
use crate::widgets::grid::CellRef;
use crate::widgets::text_input::TextInput;
use datarig_core::driver::ColumnOrigin;
use datarig_core::driver::keys::{KeyCatalog, LinkTarget, Links};
use datarig_core::query::{self, CmpOp, ColumnFacts, Cond, Target};
use datarig_core::relations::{self, Graph, Node, Stub};

/// Which way a key is followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// `g d`: to the row the cell's key references.
    Referenced,
    /// `g r`: to the rows whose key references this row.
    Referencing,
}

/// A result column traced to a column of a table of the keys: the table's id and the column's
/// name as the keys spell it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Traced {
    pub table: u32,
    pub column: String,
}

/// The other end of a key followed: a table of the keys, or one they do not hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Table(TableRef),
    Stub(Stub),
}

/// Why one key cannot be followed from the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Blocked {
    /// The other end is a table the keys do not hold ([`End::Stub`]).
    Stub,
    /// The key names columns its target (this table) does not have (SQLite).
    Unresolved(String),
    /// A column of the row's table the key needs is not in the result.
    NotInResult(String),
    /// A column of the row's table the key needs is in the result more than once.
    Twice(String),
    /// A column of the key may compare otherwise than the column it references (another type, or
    /// for `g r` another collation), or how it compares is not known. The key is checked one way,
    /// mostly the parent's, a filter compares as the column it is on does: it could miss rows
    /// the key joins, or find others.
    Compares,
}

/// One key the cursor's row can be followed through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hop {
    /// The key's name (SQLite's have none).
    pub key: Option<String>,
    /// The key's own columns (of the table that references), in its order.
    pub columns: Vec<String>,
    /// The table the tab opens on.
    pub end: End,
    /// Each column of the end the filter compares, with the result column that holds this row's
    /// value for it, in the key's order; or why there are none.
    pub pairs: Result<Vec<(String, usize)>, Blocked>,
}

/// Why the cursor's row has no key to follow at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoHop {
    /// The cursor's column comes from no table of the keys.
    Untraced,
    /// No key goes through the cursor's column (`g d`).
    NoKey,
    /// No key references the row's table (`g r`).
    NotReferenced,
}

/// A table tab to open, filtered: what a key followed from a row gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowOpen {
    pub profile: ProfileId,
    pub database: Option<String>,
    pub table: TableRef,
    /// The filter text, written by the query model.
    pub filter: String,
    pub way: Way,
}

/// A key of the row followed: the tab it opens, or why it cannot.
pub type Choice = Result<FollowOpen, Box<Off>>;

/// The names of columns `columns` of table `table` (`None` when one is not known).
fn names(k: &KeyCatalog, table: u32, columns: &[i16]) -> Option<Vec<String>> {
    let t = k.table(table)?;
    columns.iter().map(|n| t.columns.get(n).map(|c| c.name.clone())).collect()
}

/// The table a node of the graph is, as an end.
fn end_of(k: &KeyCatalog, g: &Graph, node: Node) -> End {
    match node {
        Node::Table(id) => match k.table(id) {
            Some(t) => End::Table(TableRef { schema: t.schema.clone(), name: t.name.clone() }),
            None => End::Stub(Stub::Unseen { id }),
        },
        Node::Stub(i) => End::Stub(g.stub(i).cloned().unwrap_or(Stub::Unseen { id: 0 })),
    }
}

/// The keys row `traced` (each result column's table and column, `None` for one of no table)
/// can be followed through `way` from the cursor's column `cursor`, sorted by how the chooser
/// names them; or why there is none.
pub(crate) fn hops(
    k: &KeyCatalog,
    g: &Graph,
    way: Way,
    traced: &[Option<Traced>],
    cursor: usize,
) -> Result<Vec<Hop>, NoHop> {
    let Some(Some(at)) = traced.get(cursor) else { return Err(NoHop::Untraced) };
    let Links::Read(links) = k.links() else { return Err(NoHop::NoKey) };
    let rule = k.names();
    let node = g.node_of(at.table);
    // The result column of this row's table holding column `name`: the cursor's when it is that
    // column, else the one column of that name.
    let find = |name: &str| -> Result<usize, Blocked> {
        let of =
            |t: &Option<Traced>| t.as_ref().is_some_and(|t| t.table == at.table && rule.same_column(&t.column, name));
        if of(&traced[cursor]) {
            return Ok(cursor);
        }
        let mut hits = traced.iter().enumerate().filter(|(_, t)| of(t)).map(|(i, _)| i);
        match (hits.next(), hits.next()) {
            (Some(i), None) => Ok(i),
            (None, _) => Err(Blocked::NotInResult(name.to_string())),
            (Some(_), Some(_)) => Err(Blocked::Twice(name.to_string())),
        }
    };
    let edges = match way {
        Way::Referenced => g.outgoing(node),
        Way::Referencing => g.incoming(node),
    };
    let mut out = Vec::new();
    for &e in edges {
        let edge = &g.edges()[e];
        let link = &links[edge.link];
        let Some(own) = names(k, link.table, &link.columns) else { continue };
        if way == Way::Referenced && !own.iter().any(|c| rule.same_column(c, &at.column)) {
            continue;
        }
        // The target's own table (a partition referenced is named by its own columns).
        let target_table = match &link.target {
            LinkTarget::Id { table, .. } => k.table(*table).map(|_| *table),
            LinkTarget::Named { schema, table, .. } => k.table_id(schema, table),
        };
        let target = target_table.zip(edge.target_columns.as_ref()).and_then(|(t, cols)| names(k, t, cols));
        let (end, open, row) = match way {
            Way::Referenced => (end_of(k, g, edge.to), target, Some(own.clone())),
            Way::Referencing => (end_of(k, g, edge.from), Some(own.clone()), target),
        };
        let pairs = match (&end, open, row) {
            (End::Stub(_), ..) => Err(Blocked::Stub),
            (End::Table(t), None, _) => Err(Blocked::Unresolved(t.label())),
            (_, Some(_), None) => {
                let this = end_of(k, g, edge.to);
                let name = match this {
                    End::Table(t) => t.label(),
                    End::Stub(_) => String::new(),
                };
                Err(Blocked::Unresolved(name))
            }
            (End::Table(_), Some(_), Some(_)) if way == Way::Referenced && !link.types.referenced => {
                Err(Blocked::Compares)
            }
            (End::Table(_), Some(_), Some(_))
                if way == Way::Referencing
                    && target_table
                        .zip(edge.target_columns.as_deref())
                        .and_then(|(t, cols)| relations::same_comparison(k, link, t, cols))
                        != Some(true) =>
            {
                Err(Blocked::Compares)
            }
            (End::Table(_), Some(open), Some(row)) => {
                open.into_iter().zip(row).map(|(o, r)| find(&r).map(|i| (o, i))).collect::<Result<Vec<_>, _>>()
            }
        };
        out.push(Hop { key: link.name.clone(), columns: own, end, pairs });
    }
    if out.is_empty() {
        return Err(match way {
            Way::Referenced => NoHop::NoKey,
            Way::Referencing => NoHop::NotReferenced,
        });
    }
    let order = |h: &Hop| {
        let end = match &h.end {
            End::Table(t) => t.label(),
            End::Stub(_) => String::new(),
        };
        match way {
            Way::Referenced => (h.key.clone().unwrap_or_default(), end),
            Way::Referencing => (end, h.key.clone().unwrap_or_default()),
        }
    };
    out.sort_by_key(order);
    Ok(out)
}

/// The condition of a key followed: each column equal to its value, in the key's order. A NULL
/// value is no condition (the row references nothing): `Err` with that column.
pub(crate) fn key_cond(pairs: Vec<(String, Option<query::Value>)>) -> Result<Cond, String> {
    pairs
        .into_iter()
        .map(|(col, v)| match v {
            Some(value) if value != query::Value::Null => Ok(Cond::Cmp { col, op: CmpOp::Eq, value }),
            _ => Err(col),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Cond::All)
}

impl App {
    /// `g d` (`Way::Referenced`) and `g r` (`Way::Referencing`) in the grid: the one key opens
    /// its table tab, several are asked about, and why none can be followed is said.
    pub(super) fn follow_key(&mut self, way: Way) {
        self.close_search_prompt();
        let choices = match self.follow_choices(way) {
            Ok(c) => c,
            Err(off) => return self.flash(off.notice),
        };
        if let [(_, choice)] = choices.as_slice() {
            return match choice.clone() {
                Ok(open) => self.follow_open(open),
                Err(off) => self.flash(off.notice),
            };
        }
        self.choose_key(way, choices, false);
    }

    /// The chooser of the keys `choices` the row can be followed through `way`: the one picked
    /// opens its tab, or (`peek`) is peeked at below the row.
    pub(super) fn choose_key(&mut self, way: Way, choices: Vec<(String, Choice)>, peek: bool) {
        let items = choices
            .iter()
            .enumerate()
            .map(|(i, (label, choice))| {
                let short = choice.as_ref().err().and_then(|o| o.short);
                let text = match short {
                    Some(s) => format!("{label} · {}", self.i18n.label(s)),
                    None => label.clone(),
                };
                (Some(i.to_string()), text)
            })
            .collect();
        let title = match way {
            Way::Referenced => Label::FollowPickReferenced,
            Way::Referencing => Label::FollowPickReferencing,
        };
        self.overlays.push(Overlay::Chooser(Chooser {
            title,
            items,
            selected: 0,
            filter: TextInput::default(),
            filtering: false,
            scroll: 0,
            list: Default::default(),
            hover: None,
            press: Default::default(),
            purpose: match peek {
                true => ChooserPurpose::PeekKey(choices.into_iter().map(|(_, c)| c).collect(), self.peek_from()),
                false => ChooserPurpose::FollowKey(choices.into_iter().map(|(_, c)| c).collect()),
            },
        }));
    }

    /// The key picked in the chooser: its tab opens, or why not is said.
    pub(super) fn follow_picked(&mut self, choices: Vec<Choice>, value: Option<String>) {
        let Some(choice) = value.and_then(|v| v.parse::<usize>().ok()).and_then(|i| choices.into_iter().nth(i)) else {
            return;
        };
        match choice {
            Ok(open) => self.follow_open(open),
            Err(off) => self.flash(off.notice),
        }
    }

    /// Open the filtered table tab of a key followed, the grid focused.
    pub(super) fn follow_open(&mut self, o: FollowOpen) {
        let tab =
            self.open_table_filtered(o.profile, o.database, &o.table.schema, &o.table.name, Some(o.filter.clone()));
        if let Some(tq) = self.tabs.get_mut(tab).and_then(|t| t.doc.table_query.as_deref_mut()) {
            tq.followed = Some((o.filter, o.way));
        }
        self.focus = Focus::Results;
        self.fix_focus();
    }

    /// The rows of table tab `id`'s query `q` came: when it was opened by following a key with
    /// that filter and there are none, the status line says so (once).
    pub(super) fn follow_landed(&mut self, id: TabId, q: &query::Query) {
        let Some(tq) = self.tabs.get_mut(id).and_then(|t| t.doc.table_query.as_deref_mut()) else { return };
        let Some((filter, way)) = tq.followed.take() else { return };
        if q.filter.as_ref().map(|f| f.text.as_str()) != Some(filter.as_str()) {
            return;
        }
        let empty =
            matches!(&self.tabs.get(id).map(|t| &t.results), Some(Results::Rows(rs)) if rs.rows.is_empty() && !rs.more);
        if empty {
            let n = match way {
                Way::Referenced => Notice::new(Label::FollowNotFound, Level::Warning),
                Way::Referencing => Notice::new(Label::FollowNoneReference, Level::Info),
            };
            self.tab_status(id, n);
        }
    }

    /// The keys the active tab's cursor row can be followed through `way`, each as the chooser
    /// names it with the tab it opens or why it cannot; or why there is none (what the key says,
    /// and the menu shows dimmed).
    pub(crate) fn follow_choices(&self, way: Way) -> Result<Vec<(String, Choice)>, Box<Off>> {
        Ok(self.follow_choices_keyed(way)?.into_iter().map(|(label, open, _)| (label, open)).collect())
    }

    /// [`App::follow_choices`], each with whether the cursor's cell is a column of the key on
    /// this row's side (the key's own columns `g d`'s way, the columns it references `g r`'s):
    /// known for a key that can be followed, `false` for one that cannot.
    pub(crate) fn follow_choices_keyed(&self, way: Way) -> Result<Vec<(String, Choice, bool)>, Box<Off>> {
        let warn = |m: Msg| Notice::new(m, Level::Warning);
        let off = |short: Label, m: Msg| Box::new(Off::new(short, warn(m)));
        if self.tabs.is_empty() {
            return Err(Box::new(Off::said(warn(Msg::Label(Label::FollowNoRow)))));
        }
        let t = self.tab();
        let Some(profile) = t.profile else {
            return Err(Box::new(Off::said(warn(Msg::Label(Label::RelationsNoConnection)))));
        };
        let Results::Rows(rs) = &t.results else {
            return Err(Box::new(Off::said(warn(Msg::Label(Label::FollowNoRow)))));
        };
        if t.exec.view != ResultView::Rows || rs.columns.is_empty() {
            return Err(Box::new(Off::said(warn(Msg::Label(Label::FollowNoRow)))));
        }
        let g = &t.grid;
        if !g.shown(g.col) {
            return Err(Box::new(Off::said(self.no_cell_notice())));
        }
        let (row, col) = (g.row, g.col.min(rs.columns.len() - 1));
        if row >= rs.rows.len() {
            return Err(off(Label::TableFilterByValueOffNewRow, Msg::Label(Label::FollowNewRow)));
        }
        let k = self.follow_keys(t)?;
        // The graph of this read of the keys (built once per read; the cell's look asks on
        // every frame).
        let Some(graph) = self.tab_keys(t).graph() else {
            return Err(Box::new(Off::said(Notice::new(Label::RelationsStateUnsupported, Level::Info))));
        };
        let traced: Vec<Option<Traced>> = (0..rs.columns.len()).map(|i| self.traced(t, k, i)).collect();
        let found = hops(k, graph, way, &traced, col).map_err(|why| match why {
            // Not offered in the menu: the cell has no key to follow, nothing to wait for.
            NoHop::Untraced if self.tab_prepared_language(t.id).engine().spec().catalogue.origins_of_one_table_only() => {
                Box::new(Off::said(Notice::new(Label::FollowNoOriginOneTable, Level::Info)))
            }
            NoHop::Untraced => Box::new(Off::said(Notice::new(Label::FollowNoOrigin, Level::Info))),
            NoHop::NoKey => Box::new(Off::said(Notice::new(Label::FollowNoKey, Level::Info))),
            NoHop::NotReferenced => Box::new(Off::said(Notice::new(Label::FollowNotReferenced, Level::Info))),
        })?;
        let database = t.context.database.clone();
        Ok(found
            .into_iter()
            .map(|h| {
                let label = self.hop_label(way, &h);
                let open = self.follow_plan(way, &h, profile, database.clone());
                // The result column of each of the key's columns on this row's side, the
                // cursor's own when it is one of them.
                let keyed = h.pairs.as_ref().is_ok_and(|p| p.iter().any(|&(_, i)| i == col));
                (label, open, keyed)
            })
            .collect())
    }

    /// The keys of tab `t`'s database, or why they cannot be used (not read yet, failed, locked,
    /// not read by this connection).
    /// Left out of the menu: whether the row has a key at all is not known.
    fn follow_keys<'a>(&'a self, t: &Tab) -> Result<&'a KeyCatalog, Box<Off>> {
        let off = |m: Msg, level: Level| Box::new(Off::said(Notice::new(m, level)));
        let unsupported = || off(Msg::Label(Label::RelationsStateUnsupported), Level::Info);
        match self.tab_keys(t) {
            Keys::Loaded(k, _) if matches!(k.links(), Links::NotRead) => Err(unsupported()),
            Keys::Loaded(k, _) => Ok(k),
            Keys::Failed(error) => {
                let locked = t.profile.is_some_and(|id| match self.other_database(t) {
                    None => self.conns.get(id).is_some_and(|c| c.keys_read.locked),
                    Some(db) => self.conns.aux(id, db).is_some_and(|a| a.keys_read.locked),
                });
                Err(match locked {
                    true => off(Msg::Label(Label::FollowKeysLocked), Level::Warning),
                    false => off(Msg::FollowKeysFailed { error: error.clone() }, Level::Warning),
                })
            }
            Keys::Unknown => {
                let reads = t
                    .profile
                    .and_then(|id| self.conns.get(id))
                    .and_then(|c| c.meta.as_ref())
                    .is_some_and(|s| s.caps.key_metadata);
                Err(if reads { off(Msg::Label(Label::RelationsNotYet), Level::Info) } else { unsupported() })
            }
        }
    }

    /// The table and column of keys `k` result column `col` of tab `t` comes from: the table
    /// tab's own table (by the column's name), else the column's origin.
    fn traced(&self, t: &Tab, k: &KeyCatalog, col: usize) -> Option<Traced> {
        let Results::Rows(rs) = &t.results else { return None };
        let m = &rs.columns.get(col)?.meta;
        if let Some(table) = t.doc.table.as_ref() {
            let id = k.table_id(&table.schema, &table.name)?;
            let n = k.column_number(id, &m.name)?;
            return Some(Traced { table: id, column: k.table(id)?.columns.get(&n)?.name.clone() });
        }
        let (id, n) = match m.origin.as_ref()? {
            ColumnOrigin::Pg { table, column } => (*table, *column),
            ColumnOrigin::Named { schema, table, column } => {
                let id = k.table_id(schema, table)?;
                (id, k.column_number(id, column)?)
            }
        };
        Some(Traced { table: id, column: k.table(id)?.columns.get(&n)?.name.clone() })
    }

    /// Key `h` as the chooser names it: `g d` the key, its columns and its target; `g r` the
    /// table that references, the key and its columns.
    fn hop_label(&self, way: Way, h: &Hop) -> String {
        let end = match &h.end {
            End::Table(t) => t.label(),
            End::Stub(s) => self.stub_text(s),
        };
        let columns = format!("({})", h.columns.join(", "));
        let key = match &h.key {
            Some(name) => format!("{name} {columns}"),
            None => columns,
        };
        match way {
            Way::Referenced => format!("{key} → {end}"),
            Way::Referencing => format!("{end} · {key}"),
        }
    }

    /// A table the keys do not hold, in words.
    fn stub_text(&self, s: &Stub) -> String {
        let m = match s {
            Stub::Missing { schema, table } => Msg::RelationsMissingTarget { name: format!("{schema}.{table}") },
            Stub::MissingOrUnseen { schema, table } => {
                Msg::RelationsMissingOrUnseen { name: format!("{schema}.{table}") }
            }
            Stub::Unseen { .. } => Msg::Label(Label::RelationsUnseen),
        };
        self.i18n.msg(&m).to_string()
    }

    /// The tab key `h` opens from the active tab's cursor row: its values taken as stored and
    /// written as the filter by value writes them; or why not.
    fn follow_plan(&self, way: Way, h: &Hop, profile: ProfileId, database: Option<String>) -> Choice {
        let warn = |m: Msg| Notice::new(m, Level::Warning);
        let off = |short: Label, m: Msg| Box::new(Off::new(short, warn(m)));
        let target_off = |m: Msg| off(Label::FollowOffTarget, m);
        let pairs = match &h.pairs {
            Ok(p) => p,
            Err(Blocked::Stub) => {
                return Err(target_off(match &h.end {
                    End::Stub(Stub::Missing { schema, table }) => {
                        Msg::FollowMissing { name: format!("{schema}.{table}") }
                    }
                    End::Stub(Stub::MissingOrUnseen { schema, table }) => {
                        Msg::FollowMissingOrUnseen { name: format!("{schema}.{table}") }
                    }
                    _ => Msg::Label(Label::FollowUnseen),
                }));
            }
            Err(Blocked::Unresolved(name)) => return Err(target_off(Msg::FollowUnresolved { name: name.clone() })),
            Err(Blocked::NotInResult(column)) => {
                return Err(off(Label::FollowOffColumn, Msg::FollowNotInResult { column: column.clone() }));
            }
            Err(Blocked::Twice(column)) => {
                return Err(off(Label::FollowOffColumn, Msg::FollowTwice { column: column.clone() }));
            }
            Err(Blocked::Compares) => {
                let why = match way {
                    Way::Referenced => Label::FollowReferencedComparesOtherwise,
                    Way::Referencing => Label::FollowComparesOtherwise,
                };
                return Err(off(Label::FollowOffCompares, Msg::Label(why)));
            }
        };
        let End::Table(table) = &h.end else { return Err(target_off(Msg::Label(Label::FollowUnseen))) };
        let t = self.tab();
        let Results::Rows(rs) = &t.results else {
            return Err(Box::new(Off::said(warn(Msg::Label(Label::FollowNoRow)))));
        };
        let row = t.grid.row;
        let Some(d) = self.tab_dialect(t.id) else { return Err(target_off(Msg::Label(Label::FollowUnseen))) };
        let mut values = Vec::with_capacity(pairs.len());
        let mut facts = Vec::with_capacity(pairs.len());
        for (column, i) in pairs {
            let m = &rs.columns[*i].meta;
            // A change not saved: the value shown may not be the one stored.
            if rs.over(row, *i).is_some() {
                return Err(off(Label::FollowOffUnsaved, Msg::Label(Label::FollowEdited)));
            }
            let v = match rs.cell(row, *i) {
                CellRef::Here(v) => v.clone(),
                CellRef::NotRead | CellRef::Missing => {
                    return Err(Box::new(Off::new(
                        Label::TableFilterByValueOffUnread,
                        warn(Msg::Label(Label::TableFilterByValueUnread)),
                    )));
                }
            };
            let value = match v {
                Some(v) => Some(self.by_value_value(t, rs, *i, &v, rs.class(row, *i, &v))?),
                None => None,
            };
            values.push((column.clone(), value));
            facts.push(ColumnFacts { zoned: zoned(d, m), ..ColumnFacts::new(column.clone(), column_kind(m)) });
        }
        let cond = key_cond(values).map_err(|column| {
            // The row's own column, as the result names it.
            let shown = pairs
                .iter()
                .find(|(c, _)| *c == column)
                .map_or(column.clone(), |(_, i)| rs.columns[*i].meta.name.clone());
            let m = match way {
                Way::Referenced => Msg::FollowNull { column: shown },
                Way::Referencing => Msg::FollowNullReferenced { column: shown },
            };
            Box::new(Off::new(Label::FollowOffNull, Notice::new(m, Level::Info)))
        })?;
        let mut target = Target::new(d, facts);
        target.utf8mb4 = query::filter_sql(d).is_ok_and(|f| f.plain_text(t.exec.values.as_ref()));
        let filter = query::render(&cond, &target).map_err(|e| {
            let column = render_column(&e);
            let i = pairs.iter().find(|(c, _)| Some(c) == column.as_ref()).map_or(pairs[0].1, |(_, i)| *i);
            Box::new(self.render_off(e, &target, &rs.columns[i].meta))
        })?;
        if filter.len() > FIELD_CAP {
            return Err(off(Label::TableFilterByValueOffTooLong, Msg::Label(Label::TableFilterByValueTooLong)));
        }
        if !TextInput::holds(&filter) {
            return Err(off(Label::TableFilterByValueOffLineBreak, Msg::Label(Label::TableFilterByValueNotOneLine)));
        }
        Ok(FollowOpen { profile, database, table: table.clone(), filter, way })
    }
}

/// The column a render error is about.
fn render_column(e: &query::RenderError) -> Option<String> {
    use query::RenderError as R;
    match e {
        R::InexactEquality(c)
        | R::NotNumber(c)
        | R::NotExact(c)
        | R::NotInstant(c)
        | R::NullCompare(c)
        | R::EmptyList(c)
        | R::CaseInsensitiveRefused(c)
        | R::CollationUnknown(c)
        | R::LikeRefused(c)
        | R::LikeUnknown(c)
        | R::CaseNotAscii(c) => Some(c.clone()),
        R::Engine(_) => None,
    }
}

#[cfg(test)]
mod tests;
