//! The first view of a Relations tab as cards and lines ([`layout`]): the focused card and
//! what the keys of the Relations context do with it. The focus walks the cards lane by lane;
//! `Enter` starts again from the focused table; `t` and `D` open its rows and its DDL; `y` copies
//! the focused line's join condition and `i` shows it in full; `I` shows the notes on what the
//! keys cannot tell; `c` changes the columns the cards show; `<` `>` and the wheel move the
//! view; `/` searches the tables and columns of the keys. The pointer over a card or a line
//! lights its relations in the place of the focused card's, without moving the focus.

use super::layout::{self, Density, End, Fit, Lane, Layout, Lit, START};
use super::{RelationsAction, RelationsState};
use crate::app::chooser::{Chooser, ChooserPurpose};
use crate::app::hover::PointerOn;
use crate::app::overlay::{SessionLine, SessionView, Tone as ViewTone};
use crate::app::tabs::TableRef;
use crate::app::*;
use datarig_core::driver::ddl::DdlObject;
use datarig_core::driver::keys::{KeyCatalog, LinkState, LinkTarget, Links};
use datarig_core::relations::{Card as Count, Graph, Node, Stub};

/// How far `<` and `>` move the view.
const PAN_STEP: usize = 8;

/// What a laid out view depends on: the tab, the keys read and the completion catalogue whose
/// types it shows, its start, its columns, what its cards give up, its width and its focus.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LayoutKey {
    tab: TabId,
    keys: u64,
    catalog: u64,
    start: u32,
    density: Density,
    fit: Fit,
    room: Option<usize>,
    focus: Option<Node>,
}

/// The views laid out lately, the latest last: a frame draws up to one per [`Fit`], and the
/// keys lay out one more without a width.
#[derive(Debug, Default)]
pub(crate) struct LayoutCache(std::cell::RefCell<Vec<(LayoutKey, Layout)>>);

impl LayoutCache {
    const KEEP: usize = Fit::ALL.len() + 1;

    fn get(&self, key: &LayoutKey) -> Option<Layout> {
        self.0.borrow().iter().find(|(k, _)| k == key).map(|(_, l)| l.clone())
    }

    fn put(&self, key: LayoutKey, l: Layout) {
        let mut v = self.0.borrow_mut();
        v.retain(|(k, _)| *k != key);
        if v.len() >= Self::KEEP {
            v.remove(0);
        }
        v.push((key, l));
    }
}

/// A part of the header: `Columns: keys only (c)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadPart {
    pub label: String,
    pub value: String,
    /// The key that changes it.
    pub key: Option<String>,
}

/// The first view of the active Relations tab, ready to draw.
pub struct Boxes {
    pub layout: Layout,
    /// The focused card.
    pub focus: usize,
    pub lit: Lit,
    /// Per route: drawn dashed (the server does not check every row of it).
    pub dashed: Vec<bool>,
    /// Per route: the end shown at the starting card, the same for the routes of a trunk.
    pub start_ends: Vec<End>,
    /// The parts of the header, the first the one to keep longest: the start, the density, when
    /// the keys were read and the search key.
    pub header: Vec<HeadPart>,
    /// What the marks, counts and borders mean, the first part kept longest.
    pub legend: Vec<String>,
    /// What the lines say and what the keys cannot tell, in full (`I` shows them).
    pub notes: Vec<String>,
    /// The key that shows the notes.
    pub notes_key: String,
    /// The focused relation in one line; the lines under the pointer while it is over one.
    pub focus_line: String,
    /// The card whose relations are lit: the one under the pointer, else the focused one; none
    /// while the pointer is over a line (that relation alone is lit, no card's).
    pub shown: Option<usize>,
}

/// The card of node `n` in `l` (the starting card when it is not there).
fn card_of(l: &Layout, n: Option<Node>) -> usize {
    n.and_then(|n| l.cards.iter().position(|c| c.node == n)).unwrap_or(START)
}

/// How general a count is: a count can stand for a less general one.
fn rank(c: Count) -> u8 {
    match c {
        Count::One => 0,
        Count::ZeroOrOne => 1,
        Count::Many => 2,
    }
}

/// The end each route shows at the starting card. The routes of a trunk share one label: their
/// own when they agree; else the lit route's, when it is the only one of them lit; else (none
/// lit, or several: the starting card focused) the most general of them, which holds for each.
pub fn start_ends(l: &Layout, lit: &Lit) -> Vec<End> {
    l.routes
        .iter()
        .map(|r| {
            let trunk: Vec<usize> = (0..l.routes.len()).filter(|&j| l.routes[j].trunk == r.trunk).collect();
            let ends = || trunk.iter().map(|&j| l.routes[j].start_end);
            if ends().all(|e| e.count == r.start_end.count) {
                return End { count: r.start_end.count, unknown: ends().any(|e| e.unknown) };
            }
            let lit_here: Vec<usize> = trunk.iter().copied().filter(|j| lit.routes.contains(j)).collect();
            if let [j] = lit_here[..] {
                return l.routes[j].start_end;
            }
            let count = ends().map(|e| e.count).max_by_key(|c| rank(*c)).unwrap_or(r.start_end.count);
            End { count, unknown: ends().any(|e| e.unknown) }
        })
        .collect()
}

/// The card `a` moves the focus to from card `focus`, with `page` lines of view.
fn walk(l: &Layout, focus: usize, a: RelationsAction, page: usize) -> usize {
    use RelationsAction as A;
    let li = l.lanes.iter().position(|lane| lane.contains(&focus)).unwrap_or(1);
    let lane = &l.lanes[li];
    let pos = lane.iter().position(|&c| c == focus).unwrap_or(0);
    let last = lane.len().saturating_sub(1);
    let y = |c: usize| l.cards[c].y;
    let half = (page / 2).max(1);
    match a {
        A::Down => lane.get((pos + 1).min(last)).copied().unwrap_or(focus),
        A::Up => lane.get(pos.saturating_sub(1)).copied().unwrap_or(focus),
        A::First => lane.first().copied().unwrap_or(focus),
        A::Last => lane.last().copied().unwrap_or(focus),
        A::HalfDown => {
            let to = y(focus) + half;
            lane[pos..].iter().skip(1).find(|&&c| y(c) >= to).or(lane.last()).copied().unwrap_or(focus)
        }
        A::HalfUp => {
            let to = y(focus).saturating_sub(half);
            lane[..pos].iter().rev().find(|&&c| y(c) <= to).or(lane.first()).copied().unwrap_or(focus)
        }
        A::Left | A::Right => {
            // The next lane with cards that way; the card there nearest the focused one's middle.
            let step: isize = if a == A::Left { -1 } else { 1 };
            let mut j = li as isize + step;
            while (0..3).contains(&j) && l.lanes[j as usize].is_empty() {
                j += step;
            }
            let Some(other) = usize::try_from(j).ok().and_then(|j| l.lanes.get(j)) else { return focus };
            let mid = |c: usize| (2 * l.cards[c].y + l.cards[c].h) as isize;
            other.iter().copied().min_by_key(|&c| (mid(c) - mid(focus)).abs()).unwrap_or(focus)
        }
        _ => focus,
    }
}

/// The tables and columns of `k` a search finds: `(table, text)`, tables by name, each with its
/// columns after it (partitions are their partitioned table's).
fn search_items(k: &KeyCatalog) -> Vec<(u32, String)> {
    let mut tables: Vec<_> = k.tables().filter(|(_, t)| t.partition_of.is_none() && !t.view).collect();
    tables.sort_by(|a, b| (&a.1.schema, &a.1.name).cmp(&(&b.1.schema, &b.1.name)));
    let mut items = Vec::new();
    for (id, t) in tables {
        let name = format!("{}.{}", t.schema, t.name);
        let columns: Vec<_> = t.columns.values().map(|c| (id, format!("{name} · {}", c.name))).collect();
        items.push((id, name));
        items.extend(columns);
    }
    items
}

/// The tables whose items match `query` (as the search list's filter does), each once.
fn hits(k: &KeyCatalog, query: &str) -> Vec<u32> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<u32> = Vec::new();
    for (id, text) in search_items(k) {
        if (q.is_empty() || text.to_lowercase().contains(&q)) && out.last() != Some(&id) {
            out.push(id);
        }
    }
    out
}

/// A table name as a join's alias: its first letter, lower case (`t` when it is not a letter).
fn alias(name: &str) -> String {
    match name.chars().next() {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_lowercase().to_string(),
        _ => "t".to_string(),
    }
}

/// The two tables of a link and their columns in order, by name: `None` when a name is not
/// known (a table the user cannot see).
struct LinkNames {
    child: String,
    parent: String,
    child_columns: Vec<String>,
    parent_columns: Vec<String>,
}

fn link_names(k: &KeyCatalog, g: &Graph, edge: usize) -> Option<LinkNames> {
    let Links::Read(links) = k.links() else { return None };
    let e = g.edges().get(edge)?;
    let link = links.get(e.link)?;
    let table = |n: Node| match n {
        Node::Table(id) => k.table(id).map(|t| t.name.clone()),
        Node::Stub(s) => match g.stub(s)? {
            Stub::Missing { table, .. } | Stub::MissingOrUnseen { table, .. } => Some(table.clone()),
            Stub::Unseen { .. } => None,
        },
    };
    let names = |id: u32, columns: &[i16]| -> Option<Vec<String>> {
        let t = k.table(id)?;
        columns.iter().map(|n| t.columns.get(n).map(|c| c.name.clone())).collect()
    };
    let parent_columns = match &link.target {
        LinkTarget::Id { table, columns } => names(*table, columns)?,
        LinkTarget::Named { columns, .. } => columns.clone(),
    };
    Some(LinkNames {
        child: table(e.from)?,
        parent: table(e.to)?,
        child_columns: names(link.table, &link.columns)?,
        parent_columns,
    })
}

impl App {
    /// The active Relations tab's first view, laid out: when its keys are read with links and
    /// its start has one (else the tab says why as a list).
    pub(crate) fn relations_layout(&self) -> Option<Layout> {
        self.relations_layout_fit(Fit::Full, None)
    }

    /// The same, its cards giving up what `fit` says, in a view `room` columns wide.
    fn relations_layout_fit(&self, fit: Fit, room: Option<usize>) -> Option<Layout> {
        let t = self.tab();
        let r = t.doc.relations.as_ref().filter(|_| self.relations_shown())?;
        if self.relations_state(t) != RelationsState::Shown {
            return None;
        }
        let keys = self.tab_keys(t);
        let (k, g) = (keys.catalog()?, keys.graph()?);
        let id = k.table_id(&r.start.schema, &r.start.name)?;
        // The types of the completion catalogue already read for the tab's database; none sent.
        let catalog = self.conns.catalog_in(t.profile, self.other_database(t));
        let types = (!catalog.relations.is_empty()).then_some(catalog);
        let key = LayoutKey {
            tab: t.id,
            keys: keys.read_id()?,
            catalog: self.conns.catalog_read_in(t.profile, self.other_database(t)),
            start: id,
            density: r.density,
            fit,
            room,
            focus: r.focus,
        };
        if let Some(l) = self.relations_layouts.get(&key) {
            return Some(l);
        }
        super::count_layout_build();
        // A start with no links is its card alone; the focus line says it has none.
        let l = layout::layout(k, g, id, r.density, fit, types, room, r.focus)?;
        self.relations_layouts.put(key, l.clone());
        Some(l)
    }

    /// The active Relations tab's first view as cards and lines, when it has one.
    pub fn relations_boxes(&self) -> Option<Boxes> {
        self.relations_boxes_fit(Fit::Full, None)
    }

    /// The same, its cards giving up what `fit` says, in a view `room` columns wide.
    pub fn relations_boxes_fit(&self, fit: Fit, room: Option<usize>) -> Option<Boxes> {
        let l = self.relations_layout_fit(fit, room)?;
        let t = self.tab();
        let r = t.doc.relations.as_ref()?;
        let keys = self.tab_keys(t);
        let (k, g) = (keys.catalog()?, keys.graph()?);
        let Links::Read(links) = k.links() else { return None };
        let v = self.relations_view(t)?;
        let focus = card_of(&l, r.focus);
        // The pointer over a card or a line lights its relations in the place of the focus's,
        // while it still names a card or lines of this layout.
        let hover = self.pointer_hover();
        let hovered = match hover {
            Some(PointerOn::RelationsCard(c)) if c < l.cards.len() => Some(c),
            _ => None,
        };
        let lines = match hover {
            Some(PointerOn::RelationsLine(i)) => r.line_sets.get(i).filter(|s| s.iter().all(|&j| j < l.routes.len())),
            _ => None,
        };
        let (shown, lit) = match (hovered, lines) {
            (Some(c), _) => (Some(c), l.lit(c)),
            (None, Some(set)) => (None, l.lit_routes(set)),
            (None, None) => (Some(focus), l.lit(focus)),
        };
        let say = |m: Msg| self.i18n.msg(&m).to_string();
        let label = |l: Label| self.i18n.label(l).to_string();
        let key = |a: RelationsAction| self.key_for(Action::Relations(a), Ctx::Relations);
        let dashed: Vec<bool> = l.routes.iter().map(|r| layout::dashed(links[g.edges()[r.edge].link].state)).collect();
        let density = match r.density {
            Density::All => Label::RelationsDensityAll,
            Density::Keys => Label::RelationsDensityKeys,
            Density::Names => Label::RelationsDensityNames,
        };
        let name = match self.other_database(t) {
            Some(db) => format!("{db}.{}", r.start.label()),
            None => r.start.label(),
        };
        let part = |l: Label, value: String, key: Option<String>| HeadPart { label: label(l), value, key };
        let mut header = vec![
            part(Label::RelationsHeadStart, name, None),
            part(Label::RelationsHeadColumns, label(density), Some(key(RelationsAction::Density))),
        ];
        header.extend(
            self.relations_read_at(t)
                .map(|time| part(Label::RelationsHeadRead, time, Some(key(RelationsAction::Read)))),
        );
        header.push(part(Label::RelationsHeadSearch, key(RelationsAction::Search), None));
        let on = self.icons_on();
        let mark = |m: crate::icons::KeyMark| m.text(on).to_string();
        use crate::icons::KeyMark as M;
        let mut legend = Vec::new();
        // Table names show no marks nor columns: the legend leaves them out.
        if r.density != Density::Names {
            legend.push(say(Msg::RelationsLegendMarks { pk: mark(M::Pk), fk: mark(M::Fk), uq: mark(M::Uq) }));
            let typed = l.cards.iter().any(|c| c.typed);
            legend.push(label(if typed { Label::RelationsLegendTypeNull } else { Label::RelationsLegendNull }));
        }
        legend.push(label(Label::RelationsLegendCounts));
        // The heavy border is the hovered card's while another has the focus.
        let previewed = shown.is_some_and(|c| c != focus);
        legend.push(label(match previewed {
            true => Label::RelationsLegendBordersPointer,
            false => Label::RelationsLegendBorders,
        }));
        if l.cards.iter().any(|c| c.stub.is_some()) {
            legend.push(label(Label::RelationsLegendStub));
        }
        let mut notes = Vec::new();
        let ends = l.routes.iter().flat_map(|r| [r.start_end, r.far_end]);
        // What the keys cannot tell first: the notes line shows the first in words.
        for (on, l) in [
            (v.hidden_links, Label::RelationsHiddenLinks),
            (dashed.contains(&true), Label::RelationsLegendDashed),
            (ends.clone().any(|e| e.unknown), Label::RelationsLegendUnknown),
            (v.unchecked_rows, Label::RelationsUncheckedRows),
        ] {
            if on {
                notes.push(label(l));
            }
        }
        let focus_line = match lines {
            Some(set) => self.relations_lines_line(&l, set, k, g),
            None => self.relations_focus_line(&l, focus, k, g),
        };
        let start_ends = start_ends(&l, &lit);
        let notes_key = key(RelationsAction::Notes);
        Some(Boxes { layout: l, focus, lit, dashed, start_ends, header, legend, notes, notes_key, focus_line, shown })
    }

    /// What the pointer at (`x`, `y`) is over in the view as last drawn: a card first (the
    /// lines meet the cards on their borders), else a count, else a cell of a line.
    pub(in crate::app) fn relations_hover_at(&self, x: u16, y: u16) -> Option<PointerOn> {
        if let Some(c) = self.relations_card_at(x, y) {
            return Some(PointerOn::RelationsCard(c));
        }
        let r = self.tab().doc.relations.as_ref()?;
        let hit = r.count_hits.get(&(x, y)).or_else(|| r.line_hits.get(&(x, y)));
        hit.map(|&i| PointerOn::RelationsLine(i))
    }

    /// The lines under the pointer in one line: one as the focus line says it, without the key
    /// that starts there (the keys act on the focus); several as how many and their links.
    fn relations_lines_line(&self, l: &Layout, set: &[usize], k: &KeyCatalog, g: &Graph) -> String {
        if let [i] = set {
            return self.relations_route_line(l, *i, k, g).0;
        }
        let links: Vec<String> = set.iter().map(|&i| self.relations_route_line(l, i, k, g).1).collect();
        let count = set.len() as u64;
        self.i18n.msg(&Msg::RelationsHoverLines { count, links: links.join(", ") }).to_string()
    }

    /// A card's title as words say it (a table the server named only by its id has none).
    fn relations_card_name(&self, l: &Layout, card: usize) -> String {
        let c = &l.cards[card];
        match c.title.is_empty() {
            true => self.i18n.label(Label::RelationsUnseen).to_string(),
            false => c.title.clone(),
        }
    }

    /// "1 users row", "N orders rows", said as not certain when a fact was not read.
    fn relations_count(&self, end: End, table: &str) -> String {
        let table = table.to_string();
        let m = match end.count {
            Count::One => Msg::RelationsCountOne { table },
            Count::ZeroOrOne => Msg::RelationsCountZeroOrOne { table },
            Count::Many => Msg::RelationsCountMany { table },
        };
        let count = self.i18n.msg(&m).to_string();
        match end.unknown {
            true => self.i18n.msg(&Msg::RelationsUncertain { amount: count }).to_string(),
            false => count,
        }
    }

    /// A link's state in words.
    fn relations_state_word(&self, s: LinkState) -> String {
        let l = match s {
            LinkState::Enforced => Label::RelationsLinkEnforced,
            LinkState::NotValidated => Label::RelationsLinkNotValidated,
            LinkState::NotEnforced => Label::RelationsLinkNotEnforced,
            LinkState::Disabled => Label::RelationsLinkDisabled,
            LinkState::NotTrusted => Label::RelationsLinkNotTrusted,
            LinkState::Declared => Label::RelationsLinkDeclared,
            LinkState::CheckedOnWrite => Label::RelationsLinkCheckedOnWrite,
        };
        self.i18n.label(l).to_string()
    }

    /// The focused relation in one line: `orders.user_id → users.id · N orders : 1 users ·
    /// orders_user_id_fk, enforced · Enter start here` (`i` says it in full); on the starting
    /// card, how many of its links are lit.
    fn relations_focus_line(&self, l: &Layout, focus: usize, k: &KeyCatalog, g: &Graph) -> String {
        if !matches!(k.links(), Links::Read(_)) {
            return String::new();
        }
        if l.routes.is_empty() && l.mentions.is_empty() {
            let view = self.relations_view(self.tab()).is_some_and(|v| v.view);
            let words = if view { Label::RelationsView } else { Label::RelationsNone };
            return self.i18n.label(words).to_string();
        }
        let Some(i) = l.routes.iter().position(|r| r.card == focus) else {
            let name = self.relations_card_name(l, START);
            let count = (l.routes.len() + l.mentions.len()) as u64;
            return self.i18n.msg(&Msg::RelationsFocusStart { name, count }).to_string();
        };
        let (line, _) = self.relations_route_line(l, i, k, g);
        let node = (focus != START).then(|| l.cards[focus].node);
        if self.relations_table_of(node).is_some() && focus != START {
            let key = self.key_for(Action::Relations(RelationsAction::Start), Ctx::Relations);
            return format!("{line} · {key} {}", self.i18n.label(Label::HintRelationsStart));
        }
        line
    }

    /// Route `i` in one line, `orders.user_id → users.id · N orders : 1 users ·
    /// orders_user_id_fk, enforced`, and its link alone, `orders.user_id → users.id`.
    fn relations_route_line(&self, l: &Layout, i: usize, k: &KeyCatalog, g: &Graph) -> (String, String) {
        let Links::Read(links) = k.links() else { return Default::default() };
        let route = &l.routes[i];
        let edge = &g.edges()[route.edge];
        let link = &links[edge.link];
        let (child, parent) = match route.lane {
            Lane::Left => (START, route.card),
            _ if route.card == START => (START, START),
            _ => (route.card, START),
        };
        let (child, parent) = (self.relations_card_name(l, child), self.relations_card_name(l, parent));
        // The starting card's end is the child's on the left, and on a loop.
        let (child_end, parent_end) = match route.lane == Lane::Left || route.card == START {
            true => (route.start_end, route.far_end),
            false => (route.far_end, route.start_end),
        };
        let column = |table: &str, names: String, n: usize| match n {
            1 => format!("{table}.{names}"),
            _ => format!("{table}.({names})"),
        };
        let from = column(&child, super::column_names(k, link.table, &link.columns), link.columns.len());
        let to = match &link.target {
            LinkTarget::Id { table, columns } => {
                column(&parent, super::column_names(k, *table, columns), columns.len())
            }
            LinkTarget::Named { columns, .. } => column(&parent, columns.join(", "), columns.len()),
        };
        let state = self.relations_state_word(link.state);
        let state = link.name.as_ref().map_or(state.clone(), |n| format!("{n}, {state}"));
        let counts = self.i18n.msg(&Msg::RelationsFocusCounts {
            child_count: child_end.label().to_string(),
            child,
            parent_count: parent_end.label().to_string(),
            parent,
        });
        let link = format!("{from} → {to}");
        let line = self.i18n.msg(&Msg::RelationsFocusLine { link: link.clone(), counts: counts.to_string(), state });
        (line.to_string(), link)
    }

    /// What a key does to the first view; `false`: the list's own (or not the view's).
    pub(super) fn relations_boxes_action(&mut self, a: RelationsAction) -> bool {
        use RelationsAction as A;
        match a {
            A::Back | A::Forward | A::Open | A::Read | A::Leave => return false,
            A::Search => {
                self.relations_search();
                return true;
            }
            A::NextHit | A::PrevHit => {
                self.relations_next_hit(if a == A::NextHit { 1 } else { -1 });
                return true;
            }
            _ => {}
        }
        let Some(l) = self.relations_layout() else {
            // A list: its keys walk the links; the tab's own table opens.
            return match a {
                A::Table | A::Ddl => {
                    self.relations_open(a, None);
                    true
                }
                A::Down | A::Up | A::Start => false,
                _ => true,
            };
        };
        let Some(r) = self.tab_mut().doc.relations.as_mut() else { return true };
        let focus = card_of(&l, r.focus);
        let node = |c: usize| (c != START).then(|| l.cards[c].node);
        match a {
            A::Down | A::Up | A::Left | A::Right | A::First | A::Last | A::HalfDown | A::HalfUp => {
                r.focus = node(walk(&l, focus, a, r.page));
                r.detached = false;
            }
            A::Density => {
                r.density = match r.density {
                    Density::All => Density::Keys,
                    Density::Keys => Density::Names,
                    Density::Names => Density::All,
                };
                r.detached = false;
            }
            A::PanLeft => (r.pan, r.detached) = (r.pan.saturating_sub(PAN_STEP), true),
            A::PanRight => (r.pan, r.detached) = (r.pan + PAN_STEP, true),
            A::Start => self.relations_start_at(node(focus)),
            A::Table | A::Ddl => self.relations_open(a, node(focus)),
            A::CopyJoin => self.relations_copy_join(&l, focus),
            A::Details => self.relations_details(&l, focus),
            A::Notes => self.relations_notes(),
            _ => {}
        }
        true
    }

    /// The node the active Relations tab shows focused (`None`: the starting table), as the
    /// drawing and the keys take it ([`card_of`]): a saved focus the view no longer has (the
    /// keys read again without its link) is the start.
    pub(super) fn relations_focus(&self) -> Option<Node> {
        let l = self.relations_layout()?;
        let card = card_of(&l, self.tab().doc.relations.as_ref()?.focus);
        (card != START).then(|| l.cards[card].node)
    }

    /// The table of node `n` of the active tab's keys (`None`: the starting table).
    fn relations_table_of(&self, n: Option<Node>) -> Option<TableRef> {
        let t = self.tab();
        let r = t.doc.relations.as_ref()?;
        match n {
            None => Some(r.start.clone()),
            Some(Node::Table(id)) => {
                let t = self.tab_keys(t).catalog()?.table(id)?;
                Some(TableRef { schema: t.schema.clone(), name: t.name.clone() })
            }
            Some(Node::Stub(_)) => None,
        }
    }

    /// Start again from the table of node `n` (`None`: the start, nothing to do).
    fn relations_start_at(&mut self, n: Option<Node>) {
        if n.is_none() {
            return;
        }
        let Some(to) = self.relations_table_of(n) else {
            return self.flash(Notice::new(Label::RelationsNotATable, Level::Info));
        };
        self.relations_go(to);
    }

    /// The active Relations tab starts from `to` (the start it leaves is the one to go back to).
    fn relations_go(&mut self, to: TableRef) {
        let Some(r) = self.tab_mut().doc.relations.as_mut() else { return };
        if r.start == to {
            return;
        }
        r.back.push(std::mem::replace(&mut r.start, to));
        r.forward.clear();
        r.restart();
    }

    /// `t` or `D`: the rows or the DDL of node `n`'s table (`None`: the starting table) in a tab.
    fn relations_open(&mut self, a: RelationsAction, n: Option<Node>) {
        let t = self.tab();
        let Some(id) = t.profile else {
            return self.flash(Notice::new(Label::RelationsNoConnection, Level::Warning));
        };
        let database = t.context.database.clone();
        let Some(table) = self.relations_table_of(n) else {
            return self.flash(Notice::new(Label::RelationsNotATable, Level::Info));
        };
        match a {
            RelationsAction::Ddl => {
                self.open_ddl(id, database, DdlObject::Relation { schema: table.schema, name: table.name })
            }
            _ => self.open_table(id, database, &table.schema, &table.name),
        }
    }

    /// The edge of the focused card's line (on the starting card: its loop, if it has one).
    fn relations_line(&mut self, l: &Layout, focus: usize) -> Option<usize> {
        let line = l.routes.iter().find(|r| r.card == focus).map(|r| r.edge);
        if line.is_none() {
            self.flash(Notice::new(Label::RelationsNoLine, Level::Info));
        }
        line
    }

    /// `y`: the focused line's join condition (`o.user_id = u.id`), its columns quoted for the
    /// tab's dialect.
    fn relations_copy_join(&mut self, l: &Layout, focus: usize) {
        let Some(edge) = self.relations_line(l, focus) else { return };
        let t = self.tab();
        let Some(d) = self.tab_dialect(t.id) else { return };
        let keys = self.tab_keys(t);
        let names = keys.catalog().zip(keys.graph()).and_then(|(k, g)| link_names(k, g, edge));
        let Some(n) = names else {
            return self.flash(Notice::new(Label::RelationsUnknownEnd, Level::Info));
        };
        let child = alias(&n.child);
        let mut parent = alias(&n.parent);
        if parent == child {
            parent.push('2');
        }
        let text = n
            .child_columns
            .iter()
            .zip(&n.parent_columns)
            .map(|(c, p)| format!("{child}.{} = {parent}.{}", d.quote_ident(c), d.quote_ident(p)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let done = match self.deliver(&text) {
            Ok(m) => Notice::new(Msg::RelationsCopied { method: self.method_text(m) }, Level::Success),
            Err(msg) => Notice::new(msg, Level::Error),
        };
        self.show_status(done.clone());
        self.flash(done);
    }

    /// `i`: the focused line in full: its name, its columns and whether each may be NULL, the
    /// key it references, its state and counts.
    fn relations_details(&mut self, l: &Layout, focus: usize) {
        let Some(edge) = self.relations_line(l, focus) else { return };
        let t = self.tab();
        let keys = self.tab_keys(t);
        let (Some(k), Some(g)) = (keys.catalog(), keys.graph()) else { return };
        let Links::Read(links) = k.links() else { return };
        let e = &g.edges()[edge];
        let link = &links[e.link];
        let say = |m: Msg| self.i18n.msg(&m).to_string();
        let full = |n: Node| match n {
            Node::Table(id) => k.table(id).map(|t| format!("{}.{}", t.schema, t.name)),
            Node::Stub(s) => match g.stub(s) {
                Some(Stub::Missing { schema, table } | Stub::MissingOrUnseen { schema, table }) => {
                    Some(format!("{schema}.{table}"))
                }
                _ => None,
            },
        };
        let unseen = || self.i18n.label(Label::RelationsUnseen).to_string();
        let (child, parent) = (full(e.from).unwrap_or_else(unseen), full(e.to).unwrap_or_else(unseen));
        let title = match &link.name {
            Some(name) => self.i18n.msg(&Msg::RelationsDetailTitle { name: name.clone() }),
            None => self.i18n.label(Label::RelationsDetailUnnamed),
        };
        let mut lines = vec![SessionLine::Text(
            say(Msg::RelationsDetailTables { child: child.clone(), parent: parent.clone() }),
            ViewTone::Strong,
        )];
        let own = k.table(link.table);
        let targets: Vec<String> = match &link.target {
            LinkTarget::Id { table, columns } => {
                columns.iter().map(|n| super::column_names(k, *table, std::slice::from_ref(n))).collect()
            }
            LinkTarget::Named { columns, .. } => columns.clone(),
        };
        for (i, n) in link.columns.iter().enumerate() {
            let column = own.and_then(|t| t.columns.get(n));
            let null = match column.and_then(|c| c.not_null) {
                Some(true) => Label::RelationsDetailNotNull,
                Some(false) => Label::RelationsDetailNullable,
                None => Label::RelationsDetailNullUnknown,
            };
            lines.push(SessionLine::Text(
                say(Msg::RelationsDetailColumn {
                    column: column.map_or_else(|| format!("#{n}"), |c| c.name.clone()),
                    null: self.i18n.label(null).to_string(),
                    target: targets.get(i).cloned().unwrap_or_else(|| "?".to_string()),
                }),
                ViewTone::Strong,
            ));
        }
        let key = match (&link.target, e.target_columns.as_deref()) {
            (LinkTarget::Id { table, .. }, Some(cols)) => match k.table(*table).and_then(|t| t.key_sets.as_ref()) {
                Some(s) if s.primary.as_deref().is_some_and(|p| same_set(p, cols)) => Label::RelationsDetailKeyPrimary,
                Some(s) if s.unique.iter().any(|u| same_set(u, cols)) => Label::RelationsDetailKeyUnique,
                _ if e.multiplicity.non_unique_target() => Label::RelationsDetailKeyNotUnique,
                _ => Label::RelationsDetailKeyUnknown,
            },
            _ => Label::RelationsDetailKeyUnknown,
        };
        lines.push(SessionLine::Text(self.i18n.label(key).to_string(), ViewTone::Strong));
        lines.push(SessionLine::Text(
            say(Msg::RelationsDetailState { state: self.relations_state_word(link.state) }),
            ViewTone::Strong,
        ));
        if matches!(link.state, LinkState::CheckedOnWrite | LinkState::Declared) {
            lines.push(SessionLine::Text(say(Msg::Label(Label::RelationsUncheckedRows)), ViewTone::Warning));
        }
        let route = l.routes.iter().find(|r| r.edge == edge);
        let (child_end, parent_end) = match route {
            Some(r) if r.lane == Lane::Left || r.card == START => (r.start_end, r.far_end),
            Some(r) => (r.far_end, r.start_end),
            None => return,
        };
        let (cn, pn) = (short(&child), short(&parent));
        let counts = say(Msg::RelationsCounts {
            parent_count: self.relations_count(parent_end, pn),
            child: cn.to_string(),
            child_count: self.relations_count(child_end, cn),
            parent: pn.to_string(),
        });
        let view = SessionView {
            title,
            head: Vec::new(),
            lines,
            foot: SessionLine::Text(counts, ViewTone::Muted),
            scroll: 0,
            max_scroll: 0,
            buttons: Default::default(),
        };
        self.overlays.push(Overlay::SessionView(view));
    }

    /// `I`: the notes on what the lines say and what the keys cannot tell, in full.
    fn relations_notes(&mut self) {
        let Some(b) = self.relations_boxes() else { return };
        if b.notes.is_empty() {
            return self.flash(Notice::new(Label::RelationsNoNotes, Level::Info));
        }
        let lines = b.notes.into_iter().map(|n| SessionLine::Text(n, ViewTone::Strong)).collect();
        let view = SessionView {
            title: self.i18n.label(Label::RelationsNotesTitle),
            head: Vec::new(),
            lines,
            foot: SessionLine::Text(b.legend.join(" · "), ViewTone::Muted),
            scroll: 0,
            max_scroll: 0,
            buttons: Default::default(),
        };
        self.overlays.push(Overlay::SessionView(view));
    }

    /// `/`: the tables and columns of the active tab's keys, to start at one.
    fn relations_search(&mut self) {
        let t = self.tab();
        let tab = t.id;
        let Some(k) = self.tab_keys(t).catalog() else {
            return self.flash(Notice::new(Label::RelationsNotYet, Level::Info));
        };
        let items = search_items(k).into_iter().map(|(id, text)| (Some(id.to_string()), text)).collect();
        self.overlays.push(Overlay::Chooser(Chooser {
            title: Label::RelationsSearchTitle,
            items,
            selected: 0,
            filter: TextInput::default(),
            filtering: true,
            scroll: 0,
            list: Default::default(),
            hover: None,
            press: Default::default(),
            purpose: ChooserPurpose::RelationsSearch(tab),
        }));
    }

    /// A hit of the search list picked: tab `tab` starts at its table; `n` and `N` go on from it.
    pub(in crate::app) fn relations_search_picked(&mut self, tab: TabId, value: Option<String>, query: String) {
        if self.tabs.get(tab).is_none() || self.tab().id != tab {
            return;
        }
        let Some(id) = value.and_then(|v| v.parse::<u32>().ok()) else { return };
        let at =
            self.tab_keys(self.tab()).catalog().map(|k| hits(k, &query)).and_then(|h| h.iter().position(|&i| i == id));
        if let Some(r) = self.tab_mut().doc.relations.as_mut() {
            r.search = Some((query, at.unwrap_or(0)));
        }
        if let Some(to) = self.relations_table_of(Some(Node::Table(id))) {
            self.relations_go(to);
        }
    }

    /// `n` (`d` 1) or `N` (-1): start at the next or previous table the last search finds.
    fn relations_next_hit(&mut self, d: isize) {
        let t = self.tab();
        let Some((query, at)) = t.doc.relations.as_ref().and_then(|r| r.search.clone()) else {
            let key = self.key_for(Action::Relations(RelationsAction::Search), Ctx::Relations);
            return self.flash(Notice::new(Msg::RelationsNoSearch { key }, Level::Info));
        };
        let found = self.tab_keys(t).catalog().map(|k| hits(k, &query)).unwrap_or_default();
        if found.is_empty() {
            return self.flash(Notice::new(Msg::RelationsNoHit { query }, Level::Info));
        }
        let next = (at as isize + d).rem_euclid(found.len() as isize) as usize;
        if let Some(r) = self.tab_mut().doc.relations.as_mut() {
            r.search = Some((query, next));
        }
        if let Some(to) = self.relations_table_of(Some(Node::Table(found[next]))) {
            self.relations_go(to);
        }
    }

    /// The card drawn at (`x`, `y`), if any.
    fn relations_card_at(&self, x: u16, y: u16) -> Option<usize> {
        let r = self.tab().doc.relations.as_ref()?;
        let inside = |a: &ratatui::layout::Rect| x >= a.x && x < a.x + a.width && y >= a.y && y < a.y + a.height;
        r.hits.iter().find(|(a, _)| inside(a)).map(|h| h.1)
    }

    /// A click at (`x`, `y`): the card there takes the focus (and lights its relations); a
    /// double click starts there. Returns whether it was on a card.
    pub(in crate::app) fn relations_click(&mut self, x: u16, y: u16, double: bool) -> bool {
        let (Some(card), Some(l)) = (self.relations_card_at(x, y), self.relations_layout()) else { return false };
        let node = (card != START).then(|| l.cards[card].node);
        if let Some(r) = self.tab_mut().doc.relations.as_mut() {
            (r.focus, r.detached) = (node, false);
        }
        if double {
            self.relations_start_at(node);
        }
        true
    }

    /// The wheel over the view: `d` lines down (up when negative), or sideways.
    pub(in crate::app) fn relations_wheel(&mut self, d: isize, sideways: bool) {
        let Some(r) = self.tab_mut().doc.relations.as_mut() else { return };
        let at = if sideways { &mut r.pan } else { &mut r.scroll };
        *at = (*at as isize + d).max(0) as usize;
        r.detached = true;
    }
}

/// `a` and `b` hold the same columns.
fn same_set(a: &[i16], b: &[i16]) -> bool {
    a.len() == b.len() && a.iter().all(|c| b.contains(c))
}

/// A `schema.table` name without its schema.
fn short(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(_, t)| t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::relations::layout::Route;
    use datarig_core::relations::{Multiplicity, Unknown};

    fn route(trunk: usize, count: Count) -> Route {
        let end = End { count, unknown: false };
        let multiplicity = Multiplicity { parent: count, child: Count::Many, unknown: Unknown::default() };
        Route {
            edge: 0,
            lane: Lane::Right,
            card: 1,
            trunk,
            track: 0,
            points: [(0, 0); 4],
            start_end: end,
            far_end: end,
            start_rows: Vec::new(),
            far_rows: Vec::new(),
            multiplicity,
        }
    }

    /// A trunk's routes share their label: their own when they agree, the lit one's, else the
    /// most general.
    #[test]
    fn a_trunk_shows_one_label_that_holds_for_each_line() {
        let l = Layout {
            cards: Vec::new(),
            routes: vec![route(0, Count::One), route(0, Count::ZeroOrOne), route(1, Count::One)],
            mentions: Vec::new(),
            lanes: [Vec::new(), Vec::new(), Vec::new()],
            width: 0,
            height: 0,
            density: Density::Keys,
            fit: Fit::Full,
        };
        let counts = |lit: &Lit| start_ends(&l, lit).iter().map(|e| e.count).collect::<Vec<_>>();
        assert_eq!(counts(&Lit::default()), [Count::ZeroOrOne, Count::ZeroOrOne, Count::One]);
        let lit = Lit { routes: vec![0], ..Lit::default() };
        assert_eq!(counts(&lit), [Count::One, Count::One, Count::One]);
        // Both routes of the trunk lit (the start focused): the most general again.
        let lit = Lit { routes: vec![0, 1, 2], ..Lit::default() };
        assert_eq!(counts(&lit), [Count::ZeroOrOne, Count::ZeroOrOne, Count::One]);
    }

    #[test]
    fn aliases_are_first_letters() {
        assert_eq!((alias("Orders"), alias("주문"), alias("_x")), ("o".into(), "t".into(), "t".into()));
        assert_eq!(short("shop.orders"), "orders");
    }
}
