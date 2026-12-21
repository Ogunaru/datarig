//! The plan of a statement, in the results pane's Plan tab.
//!
//! Everything that depends on how a server writes its plans is asked of the plan format the
//! tab's server gives ([`App::tab_explain`]: PostgreSQL's JSON, MySQL's tree text), never of
//! its dialect.
//!
//! `query.explain` and `query.explain_analyze` run the statement under the cursor (or the one
//! statement selected) as the format asks for its plan (PostgreSQL: `EXPLAIN (FORMAT JSON)` or
//! `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`; MySQL: `EXPLAIN FORMAT=TREE` or `EXPLAIN ANALYZE
//! FORMAT=TREE`) through the normal path of a run: the same read-only refusal, the same
//! confirmation of what may do harm, and the driver's rollback of what an `EXPLAIN ANALYZE`
//! ran. Any result of one row and one column that the format reads as its plan is shown as
//! one, so an `EXPLAIN` typed by hand in that format is too (never run again).
//!
//! A text `EXPLAIN` (any other format) stays rows, with a line under them that offers
//! `results.view_as_plan`: the statement that produced those rows (not the editor's text) is
//! asked again in the format, through the same path of a run. Never by itself: with `ANALYZE`
//! the statement runs again, so it asks first; a result whose tab moved to another connection
//! or database since is refused.
//!
//! A plan belongs to the run it came from, like its rows: a later run that delivers rows
//! replaces it; one that delivers none leaves it (from an earlier run). Its views are drawn
//! from the plan as it was read; switching views, the raw text and a copy never ask the server
//! again.

use super::*;
use datarig_core::driver::ExplainFormat;
use datarig_core::sql::plan::{self, Plan};

/// How a plan is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanView {
    /// The node tree with its numbers per node (the default).
    Tree,
    /// Cards of what to look at first (the slowest node, the worst estimate, disk reads, the
    /// times) above a compact tree.
    Summary,
    /// One row per depth, each node as wide as its share of its parent's time, parents on top.
    Icicle,
    /// The icicle upside down: parents at the bottom.
    Flame,
    /// Each node's time from its start to its first and its last row, on one axis.
    Timeline,
    /// The rows each node passed up, as bands as thick as their number (a funnel).
    Rows,
    /// Rectangles whose area is each node's own time.
    Treemap,
    /// Boxes joined by lines, a large plan moved around in.
    Boxes,
    /// The plan as text: the server's own text for a text format (MySQL's tree), else the text
    /// form of `EXPLAIN`, written from the plan.
    Raw,
}

impl PlanView {
    /// Every view, in the order `v` goes through them.
    pub const ALL: [PlanView; 9] = [
        PlanView::Tree,
        PlanView::Summary,
        PlanView::Icicle,
        PlanView::Flame,
        PlanView::Timeline,
        PlanView::Rows,
        PlanView::Treemap,
        PlanView::Boxes,
        PlanView::Raw,
    ];

    pub fn label(self) -> Label {
        match self {
            PlanView::Tree => Label::PlanViewTree,
            PlanView::Summary => Label::PlanViewSummary,
            PlanView::Icicle => Label::PlanViewIcicle,
            PlanView::Flame => Label::PlanViewFlame,
            PlanView::Timeline => Label::PlanViewTimeline,
            PlanView::Rows => Label::PlanViewRows,
            PlanView::Treemap => Label::PlanViewTreemap,
            PlanView::Boxes => Label::PlanViewBoxes,
            PlanView::Raw => Label::PlanViewRaw,
        }
    }

    /// The views that weigh nothing, all a plan of steps only shows ([`PlanView::shows`]).
    pub const STEPS: [PlanView; 3] = [PlanView::Tree, PlanView::Boxes, PlanView::Raw];

    /// The view shows something of `plan`: every view when its nodes have a cost or a time
    /// (`Plan::weighed`), else only those that weigh nothing ([`PlanView::STEPS`]: SQLite's
    /// plans have neither).
    pub fn shows(self, plan: &Plan) -> bool {
        plan.weighed() || Self::STEPS.contains(&self)
    }

    /// The view `delta` places away, around the ends.
    pub fn step(self, delta: isize) -> PlanView {
        let n = Self::ALL.len() as isize;
        let at = Self::ALL.iter().position(|v| *v == self).unwrap_or(0) as isize;
        Self::ALL[(at + delta).rem_euclid(n) as usize]
    }

    /// The tree's folds apply (the other views show every node).
    pub fn folds(self) -> bool {
        matches!(self, PlanView::Tree | PlanView::Summary | PlanView::Timeline | PlanView::Rows)
    }
}

/// What the Plan tab acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanAction {
    Down,
    Up,
    Top,
    Bottom,
    PageDown,
    PageUp,
    /// Open the selected node's children (the tree), or go to its first child.
    Expand,
    /// Close them, or go to the parent.
    Collapse,
    /// Show or hide the detail of the selected node.
    Detail,
    /// The next (`true`) or previous view.
    NextView(bool),
    View(PlanView),
    /// Move the view sideways (long lines, wide layouts).
    PanLeft,
    PanRight,
    /// The plan as the raw view shows it, or as the server sent it (JSON, a text format's
    /// text), to the clipboard.
    CopyText,
    CopyJson,
}

/// A plan as the raw view shows it: its lines, each with its node, and each node's own line.
pub struct RawText {
    pub lines: Vec<(String, Option<usize>)>,
    /// Node `i`'s own line (`psql` writes a subplan's name on a line before it).
    pub own: Vec<usize>,
    /// The widest line, in columns.
    pub widest: usize,
}

impl RawText {
    /// Node `i`'s own line.
    pub fn node_line(&self, i: usize) -> usize {
        self.own.get(i).copied().unwrap_or(0)
    }
}

/// A tab's plan and how it is shown.
pub struct PlanTab {
    pub plan: Arc<Plan>,
    /// The run it came from (its query id) and the statement of that run.
    pub query: u64,
    pub index: usize,
    /// The plan as the server sent it (copied as it is), in `format`.
    pub source: Arc<str>,
    pub format: ExplainFormat,
    pub view: PlanView,
    pub selected: usize,
    /// Nodes whose children the tree hides.
    pub collapsed: Vec<bool>,
    /// The selected node's detail is shown.
    pub detail: bool,
    /// The first line of the view on screen (kept by the renderer so the selection shows).
    pub scroll: usize,
    /// Columns the view is moved to the left.
    pub pan: usize,
    /// Lines of the view on screen at the last frame (a page).
    pub page: usize,
    /// The wheel moved the view away from the selection: it is not brought back into view
    /// until a key moves the selection.
    pub detached: bool,
    /// The raw view's text, made once.
    raw: Option<Arc<RawText>>,
    /// Where the last frame drew each node (the pointer selects them).
    pub hits: Vec<(Rect, usize)>,
    /// Where the last frame drew each view's name.
    pub view_hits: Vec<(Rect, PlanView)>,
}

impl PlanTab {
    pub fn new(plan: Plan, query: u64, index: usize, source: &str, format: ExplainFormat) -> Self {
        let n = plan.nodes.len();
        Self {
            plan: Arc::new(plan),
            query,
            index,
            source: source.into(),
            format,
            view: PlanView::Tree,
            selected: 0,
            collapsed: vec![false; n],
            detail: false,
            scroll: 0,
            pan: 0,
            page: 1,
            detached: false,
            raw: None,
            hits: Vec::new(),
            view_hits: Vec::new(),
        }
    }

    /// The raw view's text, each line with its node: a text format's text as the server sent
    /// it, else the text `psql` shows, written from the plan.
    pub fn raw(&mut self) -> Arc<RawText> {
        let (plan, source, format) = (&self.plan, &self.source, self.format);
        self.raw
            .get_or_insert_with(|| {
                let nodes = plan.nodes.len();
                let mut own = vec![0; nodes];
                let lines = if format.is_text() {
                    // A node per line that starts one (as the reader reads it: MySQL's `-> `);
                    // a line that does not belongs to the node above it.
                    let mut node: Option<usize> = None;
                    let mut next = 0;
                    let mut lines = Vec::new();
                    for (at, l) in source.lines().enumerate() {
                        if format.starts_node(l) && next < nodes {
                            own[next] = at;
                            node = Some(next);
                            next += 1;
                        }
                        lines.push((l.to_string(), node.filter(|_| !l.trim().is_empty())));
                    }
                    lines
                } else {
                    let lines = plan::text::lines(plan);
                    for (at, (_, n)) in lines.iter().enumerate().rev() {
                        if let Some(n) = n {
                            own[*n] = at;
                        }
                    }
                    // The subplan's name comes on a line before the node's own.
                    for (i, n) in plan.nodes.iter().enumerate() {
                        own[i] += usize::from(n.subplan.is_some());
                    }
                    lines
                };
                let widest = lines.iter().map(|(l, _)| crate::text::width(l)).max().unwrap_or(0);
                Arc::new(RawText { lines, own, widest })
            })
            .clone()
    }

    /// The nodes the view lists, in order: in the tree, not those under a closed node.
    pub fn visible(&self) -> Vec<usize> {
        let nodes = &self.plan.nodes;
        if !self.view.folds() {
            return (0..nodes.len()).collect();
        }
        let mut out = Vec::with_capacity(nodes.len());
        let mut i = 0;
        while i < nodes.len() {
            out.push(i);
            if self.collapsed.get(i).copied().unwrap_or(false) {
                // Skip its subtree: the nodes after it that are deeper.
                let d = nodes[i].depth;
                i += 1;
                while i < nodes.len() && nodes[i].depth > d {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        out
    }

    /// Select node `i`, opening the closed nodes above it.
    pub fn select(&mut self, i: usize) {
        if i >= self.plan.nodes.len() {
            return;
        }
        let mut p = self.plan.nodes[i].parent;
        while let Some(at) = p {
            self.collapsed[at] = false;
            p = self.plan.nodes[at].parent;
        }
        self.selected = i;
    }

    fn act(&mut self, a: PlanAction) {
        // A key brings the selection back into view; moving the view sideways keeps it where
        // it was put.
        self.detached = matches!(a, PlanAction::PanLeft | PlanAction::PanRight);
        let order = self.visible();
        let at = order.iter().position(|i| *i == self.selected).unwrap_or(0);
        let page = self.page.max(1);
        let to = |k: usize| order.get(k.min(order.len().saturating_sub(1))).copied().unwrap_or(0);
        let n = &self.plan.nodes[self.selected];
        // A node selected where every node shows opens the closed nodes above it (`select`).
        match a {
            PlanAction::Down => self.select(to(at + 1)),
            PlanAction::Up => self.select(to(at.saturating_sub(1))),
            PlanAction::Top => self.select(to(0)),
            PlanAction::Bottom => self.select(to(usize::MAX)),
            PlanAction::PageDown => self.select(to(at + page)),
            PlanAction::PageUp => self.select(to(at.saturating_sub(page))),
            PlanAction::Expand if self.view.folds() && self.collapsed[self.selected] => {
                self.collapsed[self.selected] = false
            }
            PlanAction::Expand => {
                if let Some(&c) = n.children.first() {
                    self.select(c);
                }
            }
            PlanAction::Collapse if self.view.folds() && !n.children.is_empty() && !self.collapsed[self.selected] => {
                self.collapsed[self.selected] = true
            }
            PlanAction::Collapse => {
                if let Some(p) = n.parent {
                    self.select(p);
                }
            }
            PlanAction::Detail => self.detail = !self.detail,
            PlanAction::NextView(next) => {
                // Past the views that show nothing of this plan.
                let mut v = self.view.step(if next { 1 } else { -1 });
                while !v.shows(&self.plan) {
                    v = v.step(if next { 1 } else { -1 });
                }
                self.set_view(v)
            }
            PlanAction::View(v) => self.set_view(v),
            PlanAction::PanLeft => self.pan = self.pan.saturating_sub(8),
            PlanAction::PanRight => self.pan += 8,
            PlanAction::CopyText | PlanAction::CopyJson => {}
        }
    }

    fn set_view(&mut self, v: PlanView) {
        if v != self.view && v.shows(&self.plan) {
            self.view = v;
            self.scroll = 0;
            self.pan = 0;
        }
    }
}

/// An `EXPLAIN` waiting for its confirmation to run again in the plan format, and the result it
/// was asked from: it runs only while the tab still shows that result, on the same binding.
pub struct AsPlan {
    tab: TabId,
    binding: u64,
    generation: u64,
    query: u64,
    index: Option<super::tabs::ResultKey>,
    /// The statement of the result, and what runs.
    sql: String,
    json: String,
    /// It has `ANALYZE` (what its question says).
    analyze: bool,
    /// The allowlist's question to the server (`DbCommand::CheckRepeat`) this waits for
    /// instead of the user's answer.
    check: Option<u64>,
    /// What the tab's status said before it said it was asking the server (put back when the
    /// question replaces that).
    before: Option<Notice>,
}

impl AsPlan {
    /// Its tab still shows the result it was asked from, on the same binding and session.
    fn holds(&self, app: &App) -> bool {
        app.tab().id == self.tab
            && app.tabs.get(self.tab).is_some_and(|t| {
                t.binding == self.binding
                    && t.exec.generation == self.generation
                    && t.exec.session.is_some()
                    && t.exec.query_id == self.query
                    && t.exec.shown == self.index
                    && t.exec.view == super::tabs::ResultView::Rows
                    && t.shown_sql() == self.sql
            })
    }
}

/// [`App::text_plan`] of one result: the tab, its run, the result tab, whether its rows are
/// from an earlier run, and the length of its statement name the result; the plan format it
/// would be asked again in, the tab's server's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPlan {
    key: (TabId, u64, Option<super::tabs::ResultKey>, bool, usize, Option<ExplainFormat>),
    explain: bool,
    rewritable: bool,
}

/// What a refusal of `results.view_as_plan` says.
fn not_json(e: plan::explain::NotJson) -> Notice {
    use plan::explain::NotJson;
    match e {
        NotJson::NotExplain => Notice::new(Label::PlanAsPlanNotExplain, Level::Info),
        NotJson::AlreadyJson => Notice::new(Label::PlanAsPlanAlreadyJson, Level::Info),
        NotJson::Analyzed => Notice::new(Label::PlanAsPlanAnalyzed, Level::Info),
        NotJson::Several => Notice::new(Label::PlanAsPlanSeveral, Level::Warning),
        NotJson::Unreadable => Notice::new(Label::PlanAsPlanUnreadable, Level::Warning),
    }
}

/// The plan a result is, when it is one: complete, in a shape plan format `format` (the tab's
/// server's) holds and reads (PostgreSQL: one row of a `json` column named `QUERY PLAN`; MySQL:
/// one row of a column `EXPLAIN` holding a tree; SQLite: the rows of `EXPLAIN QUERY PLAN`).
/// Its text and format come too.
pub(super) fn plan_of(
    columns: &[datarig_core::driver::ColumnMeta],
    rows: &[Vec<datarig_core::driver::Cell>],
    more: bool,
    format: Option<ExplainFormat>,
) -> Option<(Plan, String, ExplainFormat)> {
    let format = format?;
    if more {
        return None;
    }
    format.plan_of(columns, rows).map(|(p, text)| (p, text, format))
}

/// `sql` (in dialect `d`) is an `EXPLAIN` of a statement, as format `format` reads it: not
/// MySQL's `DESC t`, which describes a table.
fn explains_statement(sql: &str, d: datarig_core::sql::dialect::Dialect, format: Option<ExplainFormat>) -> bool {
    plan::is_explain_in(sql, d)
        && format.is_none_or(|f| !matches!(f.again_text(sql, d), Err(plan::explain::NotJson::NotExplain)))
}

/// A result in which the server says it has no plan of format `format` for the statement
/// (`ExplainFormat::no_plan_in`).
pub(super) fn says_no_plan(
    columns: &[datarig_core::driver::ColumnMeta],
    rows: &[Vec<datarig_core::driver::Cell>],
    format: Option<ExplainFormat>,
) -> bool {
    format.is_some_and(|f| f.no_plan_in(columns, rows))
}

impl App {
    /// `query.explain` / `query.explain_analyze`: the statement under the cursor, or the one
    /// statement selected, as the tab's plan format asks for its plan, run like any statement.
    pub(super) fn explain(&mut self, analyze: bool) {
        let (stmts, spans) = self.tab_mut().editor.run_statements();
        let stmt = match &stmts[..] {
            [] => return self.flash(Notice::new(Label::QueryNoStatement, Level::Warning)),
            [one] => one.trim().to_string(),
            more => {
                let count = more.len() as u64;
                return self.flash(Notice::new(Msg::PlanOneStatement { count }, Level::Warning));
            }
        };
        if let Some(d) = self.tab_dialect(self.tab().id)
            && plan::is_explain_in(&stmt, d)
        {
            let key = self.key_for(Action::RunStatement, Ctx::VimNormal);
            return self.flash(Notice::new(Msg::PlanAlreadyExplain { key }, Level::Warning));
        }
        if self.tab_busy(self.tab().id) {
            return self.flash_busy();
        }
        // A server without a plan format is not offered the action (`App::tab_explains`): the
        // dispatcher does nothing, as here.
        let Some(format) = self.tab_explain(self.tab().id) else { return };
        // A format with no measured form (MariaDB's JSON, SQLite): nothing is staged or sent.
        if analyze && let Some(why) = format.analyse_refused() {
            return self.flash(Notice::new(super::engine_why::why_text(&why), Level::Warning));
        }
        let sql = self.tab().as_sent(format.explain_sql(&stmt, analyze));
        self.tab_mut().editor.stage_run(std::slice::from_ref(&sql), spans);
        self.run(vec![sql]);
    }

    /// What the active tab's shown rows are for `results.view_as_plan`, worked out once per
    /// result (the hint asks every frame): their statement is an `EXPLAIN` that is not a plan
    /// yet, and the lexer can ask it again in the tab's plan format.
    fn text_plan(&self) -> TextPlan {
        let t = self.tab();
        let format = self.tab_explain(t.id);
        let key = (t.id, t.exec.query_id, t.exec.shown, t.exec.kept_log.is_some(), t.shown_sql().len(), format);
        if let Some(c) = self.text_plan_cache.get().filter(|c| c.key == key) {
            return c;
        }
        let sql = t.shown_sql();
        let Some(dialect) = self.tab_dialect(t.id) else {
            let c = TextPlan { key, explain: false, rewritable: false };
            self.text_plan_cache.set(Some(c));
            return c;
        };
        // A later result set of a batch is no plan to ask again.
        let explain = t.exec.shown.is_some_and(|k| k.set == 0)
            && t.exec.plan.as_ref().is_none_or(|p| Some(super::tabs::ResultKey::first(p.index)) != t.exec.shown)
            && explains_statement(sql, dialect, format);
        // Rows of an earlier run (statements ran since) or of a run of several are not asked
        // again: no offer.
        let alone = t.exec.kept_log.is_none() && !t.rows_log().several();
        let again = |f: ExplainFormat| f.again_text(sql, dialect).is_ok();
        let rewritable = explain && alone && format.is_some_and(again);
        let c = TextPlan { key, explain, rewritable };
        self.text_plan_cache.set(Some(c));
        c
    }

    /// The active tab shows the rows of an `EXPLAIN` that are not a plan (a text plan), and
    /// its driver produces plans: `results.view_as_plan` acts on them.
    pub fn text_plan_shown(&self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let t = self.tab();
        t.exec.view == super::tabs::ResultView::Rows
            && matches!(t.results, Results::Rows(_))
            && self.text_plan().explain
            && self.tab_explains(t.id)
    }

    /// The key context where the focus is (the results pane's own there).
    fn focus_ctx(&self) -> Ctx {
        match self.focus {
            Focus::Results if self.plan_shown() => Ctx::Plan,
            Focus::Results if self.chart_shown() => Ctx::Chart,
            Focus::Results => Ctx::Grid,
            _ => self.key_context(),
        }
    }

    /// The key bound to `a` where the focus is, if any: never one of another context (in
    /// vim's Insert mode the leader keys would type text).
    fn key_here(&self, a: Action) -> Option<String> {
        self.keymap.hint_keys(a, self.focus_ctx(), self.enhanced_keys).map(|k| crate::keymap::keys::label(&k))
    }

    /// [`App::key_here`], else the key that opens the command line there, where `a` is found
    /// by its name.
    fn key_or_commands(&self, a: Action) -> String {
        self.key_here(a).unwrap_or_else(|| self.key_for(Action::OpenCommands, self.focus_ctx()))
    }

    /// The line under a text plan that offers to view it as one, when it can be asked again,
    /// with the key that does it where the focus is.
    pub fn text_plan_hint(&self) -> Option<String> {
        if !self.text_plan_shown() || !self.text_plan().rewritable {
            return None;
        }
        let msg = match self.key_here(Action::ExplainAsPlan) {
            Some(key) => Msg::PlanAsPlanHint { key },
            None => Msg::PlanAsPlanHintCommands { key: self.key_for(Action::OpenCommands, self.focus_ctx()) },
        };
        Some(self.i18n.msg(&msg).to_string())
    }

    /// `results.view_as_plan` is not available: why, in the words that help (the text plan is
    /// in another result tab or the pane is hidden, the rows are a plan already), and for a menu
    /// the few words shown next to it (none when the result shown is no plan at all: a menu
    /// leaves it out then).
    pub(super) fn explain_as_plan_off(&self) -> super::menu::Off {
        use super::menu::Off;
        use super::tabs::ResultView;
        let t = self.tab();
        let log = t.rows_log();
        let is_plan =
            |i: super::tabs::ResultKey| i.set == 0 && t.exec.plan.as_ref().is_some_and(|p| p.index == i.statement);
        let (dialect, format) = (self.tab_dialect(t.id), self.tab_explain(t.id));
        let text_plan = t.result_tabs().into_iter().any(|i| {
            !is_plan(i)
                && i.set == 0
                && dialect.is_some_and(|d| {
                    log.statements.get(i.statement).is_some_and(|s| explains_statement(&s.sql, d, format))
                })
        });
        if text_plan && !self.results_shown() {
            let key = self.key_or_commands(Action::Panel(super::action::PanelAction::Toggle));
            Off::new(Label::MenuOffPlanHidden, Notice::new(Msg::PlanAsPlanShowFirst { key }, Level::Info))
        } else if text_plan {
            let key = match (self.key_here(Action::ResultTab(false)), self.key_here(Action::ResultTab(true))) {
                (Some(prev), Some(next)) => format!("{prev}/{next}"),
                _ => self.key_or_commands(Action::ResultTab(true)),
            };
            Off::new(Label::MenuOffPlanHidden, Notice::new(Msg::PlanAsPlanShowFirst { key }, Level::Info))
        } else if t.exec.view == ResultView::Rows && t.exec.shown.is_some_and(is_plan) {
            Off::new(Label::MenuOffPlanAlready, Notice::new(Label::PlanAsPlanAlreadyJson, Level::Info))
        } else {
            Off::said(Notice::new(Label::PlanAsPlanNotExplain, Level::Info))
        }
    }

    /// `results.view_as_plan`: the statement of the shown text plan asked again in the tab's plan
    /// format (PostgreSQL: with `FORMAT JSON`; MySQL: as `EXPLAIN FORMAT=TREE`), run like any
    /// statement. What the editor holds now does not matter. It is refused unless the tab
    /// is still where those rows were read, on the same session, with nothing run since or
    /// beside it (a setting, a temporary table, a prepared statement would make it another
    /// plan); what runs more than the planner (`ANALYZE`, an `EXECUTE`'s parameters) asks first.
    pub(super) fn explain_as_plan(&mut self) {
        let t = self.tab();
        let (id, sql) = (t.id, t.shown_sql().to_string());
        if self.waiting_as_plan(id) {
            return self.flash(Notice::new(Label::PlanAsPlanChecking, Level::Info));
        }
        if self.tab_busy(id) {
            return self.flash_busy();
        }
        let Some(format) = self.tab_explain(id) else { return };
        let Some(dialect) = self.tab_dialect(id) else { return };
        let json = match format.again(&sql, dialect) {
            Ok(j) => j,
            Err(e) => return self.flash(not_json(e)),
        };
        let t = self.tab();
        let log = t.rows_log();
        // Read on another connection, database or schema than the tab's now, or on a session
        // that is gone (what it set went with it).
        if log.binding != t.binding || t.exec.session.is_none() || log.generation != t.exec.generation {
            return self.flash(Notice::new(Label::PlanAsPlanMoved, Level::Warning));
        }
        // Statements ran since (the rows are from an earlier run), or beside it.
        if t.exec.kept_log.is_some() {
            return self.flash(Notice::new(Label::PlanAsPlanSince, Level::Warning));
        }
        if log.several() {
            return self.flash(Notice::new(Label::PlanAsPlanBatch, Level::Warning));
        }
        // A read-only profile refuses it now rather than after the question.
        if let Some(pid) = t.profile
            && let Some(refused) = self.read_only_refusal(id, pid, std::slice::from_ref(&json.sql))
        {
            return self.tab_status(id, refused);
        }
        // Refused now too when the session would refuse it (MariaDB's own executable comments).
        if let Some(refused) = self.m_bang_refusal(id, &[json.statement.clone(), json.sql.clone()]) {
            return self.tab_status(id, refused);
        }
        let p = AsPlan {
            tab: id,
            binding: t.binding,
            generation: t.exec.generation,
            query: t.exec.query_id,
            index: t.exec.shown,
            sql,
            json: json.sql,
            analyze: json.analyze,
            check: None,
            before: None,
        };
        // One wait at a time: one on another tab ends here, said there.
        if let Some(old) = self.pending_as_plan.take().filter(|o| o.check.is_some() && o.tab != id) {
            self.tab_status(old.tab, Notice::new(Label::PlanAsPlanStale, Level::Warning));
        }
        if json.evaluates {
            return self.ask_as_plan(p);
        }
        // Its text is on the allowlist: what only the server can tell (a view, a name a user's
        // function or operator shadows) is asked first; the answer runs it or asks.
        self.query_seq += 1;
        let check = self.query_seq;
        self.send_tab(id, DbCommand::CheckRepeat { id: check, sql: json.statement });
        let before = self.tab().status.clone();
        self.pending_as_plan = Some(AsPlan { check: Some(check), before, ..p });
        self.tab_status(id, Notice::new(Label::PlanAsPlanChecking, Level::Info));
    }

    /// Ask whether to run `p` again, showing the statement that runs whole.
    fn ask_as_plan(&mut self, p: AsPlan) {
        let (title, text) = if p.analyze {
            (Label::PlanAsPlanAnalyzeTitle, Label::PlanAsPlanAnalyzeText)
        } else {
            (Label::PlanAsPlanAgainTitle, Label::PlanAsPlanAgainText)
        };
        let sql = p.json.clone();
        self.pending_as_plan = Some(AsPlan { check: None, ..p });
        self.confirm(title, text, Label::PlanAsPlanAnalyzeKeys, ConfirmAction::ExplainAgain);
        if let Some(c) = self.overlays.pushed_confirm_mut().filter(|c| c.action == ConfirmAction::ExplainAgain) {
            c.statement = Some(super::overlay::ConfirmStatement::new(sql));
        }
    }

    /// The server answered the allowlist's question `check` for a text plan of tab `tab`: it
    /// runs when the server has nothing against it, else it asks; an answer for a result that
    /// changed meanwhile is dropped.
    pub(super) fn as_plan_checked(
        &mut self,
        tab: TabId,
        check: u64,
        result: Result<(), datarig_core::driver::DbError>,
    ) {
        if !self.pending_as_plan.as_ref().is_some_and(|p| p.tab == tab && p.check == Some(check)) {
            return;
        }
        let Some(p) = self.pending_as_plan.take() else { return };
        if !p.holds(self) {
            return self.tab_status(p.tab, Notice::new(Label::PlanAsPlanStale, Level::Warning));
        }
        // The question opens by itself ([`App::by_itself`]).
        let free = self.may_open_by_itself(false) && !self.key_context().is_text_input();
        match result {
            Ok(()) => self.run_in(p.tab, vec![p.json]),
            // Never over a dialog or into what the user types: the next press asks.
            Err(_) if !free => {
                let key = self.key_or_commands(Action::ExplainAsPlan);
                let n = Notice::new(Msg::PlanAsPlanAskAgain { key }, Level::Warning);
                self.tab_status(p.tab, n.clone());
                self.flash(n);
            }
            Err(_) => {
                // The question replaces "asking the server".
                let (tab, before) = (p.tab, p.before.clone());
                if let Some(t) = self.tabs.get_mut(tab) {
                    t.status = before.clone();
                }
                if self.tab().id == tab {
                    self.status = before;
                }
                self.by_itself(|app| app.ask_as_plan(p))
            }
        }
    }

    /// Tab `tab` waits for the server's answer to view its text plan as a plan.
    pub(super) fn waiting_as_plan(&self, tab: TabId) -> bool {
        self.pending_as_plan.as_ref().is_some_and(|p| p.tab == tab && p.check.is_some())
    }

    /// A wait for the server's answer lives only while its tab is there with the same
    /// session: when that is gone (lost, replaced, the tab closed) the answer never comes, so
    /// the wait ends here, said once. Called after every event.
    pub(super) fn sweep_as_plan(&mut self) {
        let Some(p) = self.pending_as_plan.as_ref().filter(|p| p.check.is_some()) else { return };
        let alive = self.tabs.get(p.tab).is_some_and(|t| t.exec.generation == p.generation && t.exec.session.is_some());
        if !alive {
            self.end_as_plan_wait();
        }
    }

    /// End the wait for the server's answer, if there is one: said on its tab (a notice of the
    /// moment when it is the active one, its last outcome otherwise).
    pub(super) fn end_as_plan_wait(&mut self) {
        let Some(p) = self.pending_as_plan.take_if(|p| p.check.is_some()) else { return };
        let n = Notice::new(Label::PlanAsPlanWaitEnded, Level::Warning);
        // Its tab's last outcome (no longer "asking"), and a notice of the moment when the tab
        // is the active one or is gone.
        let here = self.tabs.is_empty() || self.tab().id == p.tab || self.tabs.get(p.tab).is_none();
        self.tab_status(p.tab, n.clone());
        if here {
            self.flash(n);
        }
    }

    /// The question was answered no: not run, said on its tab.
    pub(super) fn as_plan_declined(&mut self) {
        if let Some(p) = self.pending_as_plan.take() {
            self.tab_status(p.tab, Notice::new(Label::SafetyConfirmCancelled, Level::Warning));
        }
    }

    /// Running the `EXPLAIN` again was confirmed: it runs while its tab still shows the result
    /// it was asked from, on the same binding and session.
    pub(super) fn explain_as_plan_confirmed(&mut self) {
        let Some(p) = self.pending_as_plan.take() else { return };
        if !p.holds(self) {
            return self.tab_status(p.tab, Notice::new(Label::PlanAsPlanStale, Level::Warning));
        }
        self.run_in(p.tab, vec![p.json]);
    }

    /// The active tab shows a plan.
    pub fn plan_shown(&self) -> bool {
        !self.tabs.is_empty()
            && self.tab().exec.view == super::tabs::ResultView::Plan
            && self.tab().exec.plan.is_some()
            && self.results_shown()
    }

    pub(super) fn plan_action(&mut self, a: PlanAction) {
        if let PlanAction::CopyText | PlanAction::CopyJson = a {
            return self.copy_plan(a == PlanAction::CopyJson);
        }
        let t = self.tab_mut();
        let Some(p) = t.exec.plan.as_mut() else { return };
        // Choosing a view shows the plan.
        if matches!(a, PlanAction::View(_) | PlanAction::NextView(_)) {
            t.exec.view = super::tabs::ResultView::Plan;
        }
        p.act(a);
    }

    /// The plan as the raw view shows it (or as the server sent it) to the clipboard. A text
    /// format's plan is the same text either way.
    fn copy_plan(&mut self, sent: bool) {
        let Some(p) = self.tab_mut().exec.plan.as_mut() else { return };
        let json = sent && !p.format.is_text();
        let text = match sent || p.format.is_text() {
            true => p.source.to_string(),
            false => p.raw().lines.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("\n"),
        };
        let count = text.lines().count() as u64;
        let done = match self.deliver(&text) {
            Ok(m) => {
                let method = self.method_text(m);
                let msg = if json { Msg::PlanCopiedJson { count, method } } else { Msg::PlanCopied { count, method } };
                Notice::new(msg, Level::Success)
            }
            Err(msg) => Notice::new(msg, Level::Error),
        };
        self.show_status(done.clone());
        self.flash(done);
    }

    /// A click on the Plan tab at (x, y): a view's name shows it; a node is selected (a second
    /// click soon after on the same node shows or hides its detail).
    pub(super) fn plan_click(&mut self, x: u16, y: u16, double: bool) {
        let at = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let t = self.tab_mut();
        let Some(p) = t.exec.plan.as_mut() else { return };
        if let Some(v) = p.view_hits.iter().find(|(r, _)| at(r)).map(|h| h.1) {
            return p.set_view(v);
        }
        if let Some(i) = p.hits.iter().find(|(r, _)| at(r)).map(|h| h.1) {
            if double && p.selected == i {
                p.detail = !p.detail;
            }
            p.select(i);
        }
    }

    /// The wheel over the Plan tab: the view scrolls (the selection stays).
    pub(super) fn plan_scroll(&mut self, d: isize, sideways: bool) {
        let Some(p) = self.tab_mut().exec.plan.as_mut() else { return };
        if sideways {
            p.pan = (p.pan as isize + d.signum() * 4).max(0) as usize;
            p.detached = true;
        } else {
            p.scroll = (p.scroll as isize + d).max(0) as usize;
            p.detached = true;
        }
    }
}
