//! The workspace: the explorer on the left; the tabs with the editor and results on the right,
//! or the welcome panel while there is no profile; the status bar at the bottom.

use crate::app::action::Action;
use crate::app::hover::PointerOn;
use crate::app::tabs::{DdlState, ResultKey, ResultView};
use crate::app::tips::{Place, STEPS};
use crate::app::{App, Focus, Layout, Paging, Results};
use crate::keymap::Ctx;
use crate::text::{clip, width, wrap, wrap_words};
use crate::theme;
use crate::widgets::explorer::draw_explorer;
use crate::widgets::popup::draw_popup;
use crate::widgets::statusbar::draw_status;
use crate::widgets::tabbar::draw_tab_bar;
use crate::widgets::{panel, panel_with_status, put};
use datarig_i18n::fmt_count;
use datarig_i18n::{Label, Msg};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout as RLayout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Widget;

/// Explorer, editor, results and status bar. Returns where the hardware cursor belongs.
pub(crate) fn draw_workspace(f: &mut Frame, app: &mut App) -> Option<(u16, u16)> {
    let th = theme::cur();
    let area = f.area();
    // A second instance says so on a line of its own at the top.
    let banner = u16::from(app.read_only);
    let rows = RLayout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(banner), Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    if app.read_only {
        let r = rows[0];
        f.buffer_mut().set_style(r, Style::new().bg(th.warning).fg(th.bg));
        let text = match app.workspace_newer {
            Some(version) => app.i18n.msg(&Msg::WorkspaceNewer { version: version.to_string() }),
            None => app.i18n.label(Label::WorkspaceReadOnly),
        };
        let style = Style::new().fg(th.bg).bg(th.warning).add_modifier(Modifier::BOLD);
        let mark = crate::icons::warning(app.icons_on());
        put(f.buffer_mut(), r.x + 1, r.y, &format!("{mark} {text}"), r.width.saturating_sub(2) as usize, style);
    }
    let rows = [rows[1], rows[2]];
    let old_pages = (app.layout.page_prev, app.layout.page_next);
    // A zoomed pane takes the tabs' place and the explorer's; a hidden explorer leaves its
    // place to the tabs. `Layout` records what is drawn, for the mouse too.
    let zoom = app.zoomed();
    let tree_w = match zoom.is_none() && app.explorer_shown() {
        true => crate::app::pane::explorer_width(rows[0].width, app.explorer.width),
        false => 0,
    };
    let cols = RLayout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(tree_w), Constraint::Min(1)])
        .split(rows[0]);
    let (tree, right) = (cols[0], cols[1]);
    let mut filter_cursor = None;
    if tree.width > 0 {
        filter_cursor = draw_tree(app, tree, f.buffer_mut());
    }
    let base = Layout { workspace: rows[0], ..Layout::default() };
    let edge = |tree: Rect| match tree.width {
        0 => Rect::default(),
        w => Rect { x: tree.x + w - 1, width: 1, ..tree },
    };

    if app.welcome_shown() {
        app.layout = Layout { tree, explorer_edge: edge(tree), editor: right, ..base };
        draw_welcome(app, right, f.buffer_mut());
        draw_status(app, rows[1], f.buffer_mut());
        return filter_cursor;
    }
    if app.tabs.is_empty() {
        app.layout = Layout { tree, explorer_edge: edge(tree), editor: right, ..base };
        draw_empty(app, right, f.buffer_mut());
        draw_status(app, rows[1], f.buffer_mut());
        return filter_cursor;
    }

    let bar_and_panes = RLayout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(right);
    let body = bar_and_panes[1];
    app.layout = Layout { tree, explorer_edge: edge(tree), body, ..base };

    app.layout.tab_bar = bar_and_panes[0];
    app.drop_hover_of_other_tab();
    let mut hits = draw_tab_bar(app, bar_and_panes[0], f.buffer_mut());
    // The bar laid out otherwise (a tab closed, added, scrolled, the screen resized): what was
    // under the pointer is not there any more.
    if hits != app.pointer.tab_hits && matches!(app.pointer_on, Some(PointerOn::Tab(_))) {
        app.pointer_on = None;
        hits = draw_tab_bar(app, bar_and_panes[0], f.buffer_mut());
    }
    app.pointer.tab_hits = hits;

    // A Monitor tab: its views in the editor's and results' place.
    if app.tab().is_monitor() && !matches!(zoom, Some(Focus::Tree)) {
        app.layout.results = body;
        crate::widgets::monitor::draw_monitor(app, body, f.buffer_mut());
        draw_status(app, rows[1], f.buffer_mut());
        return (app.focus == Focus::Tree).then_some(filter_cursor).flatten();
    }
    // A Relations tab: its view in the editor's and results' place.
    if app.tab().is_relations() && !matches!(zoom, Some(Focus::Tree)) {
        app.layout.results = body;
        crate::widgets::relations::draw_relations(app, body, f.buffer_mut());
        draw_status(app, rows[1], f.buffer_mut());
        return (app.focus == Focus::Tree).then_some(filter_cursor).flatten();
    }
    // A table tab: its results at full height. A query tab: the editor, and below it the
    // results pane once it ran, sized or hidden per tab. A zoomed pane: that pane alone.
    let (editor_area, results_area) = match zoom {
        Some(Focus::Tree) => {
            app.layout.tree = body;
            filter_cursor = draw_tree(app, body, f.buffer_mut());
            (None, None)
        }
        Some(Focus::Inspector) => {
            // No grid drawn: a cell lit there is not under the pointer.
            app.drop_cell_hover();
            app.layout.detail = body;
            crate::widgets::inspector::draw_inspector(app, body, f.buffer_mut());
            (None, None)
        }
        Some(Focus::Editor) => (Some(body), None),
        Some(Focus::Results) => (None, Some(body)),
        None if app.tab().is_table() => (None, Some(body)),
        None if !app.results_shown() => (Some(body), None),
        None => {
            let rows = crate::app::pane::results_rows(body.height, app.tab().pane.share);
            let editor = Rect { height: body.height - rows, ..body };
            let results = Rect { y: body.y + body.height - rows, height: rows, ..body };
            app.layout.divider = Rect { height: 1, ..results };
            (Some(editor), Some(results))
        }
    };
    let cursor = match editor_area {
        Some(area) => draw_editor(app, area, f.buffer_mut()),
        None => (0, 0),
    };
    app.layout.editor_cursor = cursor;
    if let Some(area) = results_area {
        draw_results_pane(app, area, f.buffer_mut());
    }
    // A peek the results did not draw closes here, so the status line says why in this frame.
    app.peek_frame_end();
    // The paging arrows: highlighted under the pointer, unless they moved since.
    if (app.layout.page_prev, app.layout.page_next) != old_pages
        && matches!(app.pointer_on, Some(PointerOn::PagePrev | PointerOn::PageNext))
    {
        app.pointer_on = None;
    }
    match app.pointer_hover() {
        Some(PointerOn::PagePrev) => f.buffer_mut().set_style(app.layout.page_prev, crate::widgets::pointer_style()),
        Some(PointerOn::PageNext) => f.buffer_mut().set_style(app.layout.page_next, crate::widgets::pointer_style()),
        _ => {}
    }
    // The inspector's entries take a click as a dialog's rows do: once on screen, uncovered.
    // Not drawn (the Cell tab, the inspector hidden or not next to rows) or under a dialog: none
    // stays lit.
    let entries = app.layout.detail_list.height > 0 && !app.modal_open();
    let now = app.now();
    app.pointer.detail_press.drawn(entries, now);
    if !entries && matches!(app.pointer_on, Some(PointerOn::Detail(_))) {
        app.pointer_on = None;
    }

    draw_status(app, rows[1], f.buffer_mut());

    let owner = app.tab().popup.as_ref().map(|p| p.owner);
    if editor_area.is_some()
        && owner == Some(crate::app::PopupOwner::Editor)
        && app.focus == Focus::Editor
        && !app.modal_open()
    {
        draw_popup(app, cursor, area, f.buffer_mut());
    }
    // Real terminal cursor at the focused text input so IME preedit appears in place.
    if app.focus == Focus::Tree {
        filter_cursor
    } else {
        match app.focus {
            Focus::Results => app.layout.grid_prompt_cursor,
            _ => (app.focus == Focus::Editor && editor_area.is_some()).then_some(cursor),
        }
    }
}

/// The explorer in `area`, with its border. Returns where the filter's cursor is.
fn draw_tree(app: &mut App, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
    let focused = app.focus == Focus::Tree;
    let tb = panel(&app.i18n.label(Label::PaneTreeTitle), focused, area.width);
    let inner = tb.inner(area);
    tb.render(area, buf);
    draw_explorer(app, inner, buf, focused)
}

/// A file tab's pane title: its path (`~` for the home folder), clipped from the left to fit
/// a pane `width` wide, and "read-only file" when it may not be written.
fn file_title(app: &App, f: &crate::app::tabs::FileDoc, width: u16) -> datarig_i18n::Localized {
    let path = datarig_core::textfile::path::display(&f.path, app.home().as_deref());
    let title = |path: String| match f.read_only {
        true => app.i18n.msg(&Msg::PaneEditorFileReadOnly { path }),
        false => app.i18n.msg(&Msg::PaneEditorFile { path }),
    };
    // The panel clips its title to the width less 6 columns.
    let room = (width as usize).saturating_sub(6);
    let over = crate::text::width(&title(path.clone())).saturating_sub(room);
    if over == 0 {
        return title(path);
    }
    // `…` and the end of the path, cut at a whole character.
    let mut cut = 0;
    let mut dropped = 0;
    for (i, c) in path.char_indices() {
        if dropped > over {
            cut = i;
            break;
        }
        dropped += crate::text::width(c.encode_utf8(&mut [0; 4]));
        cut = i + c.len_utf8();
    }
    title(format!("…{}", &path[cut..]))
}

/// The editor pane of a query tab: the connection bar (or the unbound banner) on its first
/// line, then the text. Returns where the cursor is.
fn draw_editor(app: &mut App, area: Rect, buf: &mut Buffer) -> (u16, u16) {
    // A saved query by its path in the folder of saved queries.
    let name = match app.tab().script() {
        Some(p) => datarig_core::scripts::stem_path(p).to_string(),
        None => crate::widgets::tabbar::document_name(app, app.tab()),
    };
    let title = match (&app.tab().doc.file, app.tab().is_ddl()) {
        (Some(f), _) => file_title(app, f, area.width),
        (None, true) => app.i18n.msg(&Msg::PaneEditorDdl { name }),
        (None, false) => app.i18n.msg(&Msg::PaneEditorScript { name }),
    };
    let eb = panel(&title, app.focus == Focus::Editor, area.width);
    let mut einner = eb.inner(area);
    eb.render(area, buf);
    if einner.height > 2 {
        let line = Rect { height: 1, ..einner };
        if app.tab().profile.is_none() {
            draw_unbound_banner(app, line, buf);
        } else {
            draw_connection_bar(app, line, buf);
        }
        einner = Rect { y: einner.y + 1, height: einner.height - 1, ..einner };
    }
    app.layout.editor = area;
    app.layout.editor_text = einner;
    // A DDL tab not read (yet, or locked, or failed): what it is waiting for, never a part of
    // an earlier read.
    if let Some(text) = ddl_state_text(app) {
        let th = theme::cur();
        let color = match app.tab().doc.ddl.as_ref().map(|d| &d.state) {
            Some(DdlState::Locked) => th.warning,
            Some(DdlState::Failed(_)) => th.error,
            _ => th.fg_dim,
        };
        for (i, l) in
            wrap_words(&text, einner.width.saturating_sub(1) as usize).iter().take(einner.height as usize).enumerate()
        {
            buf.set_stringn(
                einner.x + 1,
                einner.y + i as u16,
                l,
                einner.width.saturating_sub(1) as usize,
                Style::new().fg(color).bg(th.bg),
            );
        }
        return (einner.x, einner.y);
    }
    let ddl = app.tab().is_ddl();
    // The statement of the run marked on the text that runs now (not a fetch of more rows or a
    // count), with the spinner's frame.
    let (now, icons, hints) = (app.now(), app.icons_on(), app.prefs.run_hints == datarig_core::config::RunHints::On);
    let t = app.tab();
    let running = t
        .exec
        .running
        .filter(|r| !r.fetch && !r.count && !r.export && !r.apply && !r.peek && t.editor.active_run() == Some(r.id))
        .and_then(|r| t.exec.run.current().map(|i| (i, crate::widgets::spinner_at(r.started, now))));
    let editor = &mut app.tabs.active_mut().editor;
    editor.set_running(running);
    editor.run_hints = hints;
    editor.icons = icons;
    // The statement a run would take (the selection instead, while there is one: the editor
    // marks it itself).
    let stmt = match editor.mode {
        crate::widgets::editor::Mode::Visual => None,
        // A DDL tab runs nothing.
        _ if ddl => None,
        _ => editor.current_statement().map(|(start, end, _)| (start, end)),
    };
    let cursor = editor.render(einner, buf, stmt);
    // A console with no text, focused: a tip on its lines (gone with the first character).
    let empty = editor.lines.iter().all(String::is_empty);
    if empty && !ddl && app.focus == Focus::Editor && einner.height > 3 {
        let (x, w) = (einner.x + EDITOR_TIP_INDENT, einner.width.saturating_sub(EDITOR_TIP_INDENT + 1) as usize);
        draw_tip(app, Place::EmptyEditor, x, einner.y + 2, w, einner.y + einner.height, buf);
    }
    cursor
}

/// Where the empty editor's tip starts: past the line number column of its one line.
const EDITOR_TIP_INDENT: u16 = 4;

/// What a DDL tab shows instead of its text while it has none: not read yet, waiting, locked
/// (only that: nothing was read) or why it could not be read, with the key that reads it.
fn ddl_state_text(app: &App) -> Option<String> {
    let d = app.tab().doc.ddl.as_ref()?;
    let key = app.key_for(Action::ReloadDdl, Ctx::Ddl);
    let msg = match &d.state {
        DdlState::Loaded => return None,
        DdlState::NotLoaded => Msg::DdlStateNotLoaded { key },
        DdlState::Connecting => Msg::Label(Label::DdlStateConnecting),
        DdlState::Loading => Msg::Label(Label::DdlStateLoading),
        DdlState::Locked => Msg::DdlStateLocked { key },
        DdlState::Failed(error) => Msg::DdlStateFailed { error: error.clone(), key },
    };
    Some(app.i18n.msg(&msg).to_string())
}

/// The results pane: its frame (a query tab's title with the paging state, its strip; a table
/// tab's strip on the border and its query bar), the grid, and the inspector on the right of
/// the grid when it is shown as a panel.
fn draw_results_pane(app: &mut App, area: Rect, buf: &mut Buffer) {
    // The chart follows the result before its title names it.
    if app.chart_shown() {
        app.chart_sync();
    }
    let panel_w = app.inspector_shown().then(|| crate::widgets::inspector::width_for(area.width)).flatten();
    let (grid_area, detail_area) = match panel_w {
        Some(w) => (Rect { width: area.width - w, ..area }, Rect { x: area.x + area.width - w, width: w, ..area }),
        None => (area, Rect::default()),
    };
    app.layout.results = grid_area;
    app.layout.detail = detail_area;
    (app.layout.page_prev, app.layout.page_next) = (Rect::default(), Rect::default());
    let content = if app.tab().is_table() {
        draw_table_frame(app, grid_area, buf)
    } else {
        app.qbar.press.drawn(false, app.now());
        app.qbar.drawn_for = None;
        draw_query_frame(app, grid_area, buf)
    };
    // Another view than the rows: no grid, so no cell of it is under the pointer (it would
    // still be lit when the rows come back).
    let rows = !matches!(app.tab().exec.view, ResultView::Messages | ResultView::Changes)
        && !app.plan_shown()
        && !app.chart_shown();
    if !rows {
        app.drop_cell_hover();
    }
    if app.tab().exec.view == ResultView::Messages {
        draw_messages(app, content, buf);
    } else if app.changes_shown() {
        crate::widgets::changes::draw_changes(app, content, buf);
    } else if app.plan_shown() {
        crate::widgets::plan::draw_plan(app, content, buf);
    } else if app.chart_shown() {
        crate::widgets::chart::draw_chart(app, content, buf);
    } else {
        draw_results(app, content, buf);
    }
    if panel_w.is_some() {
        crate::widgets::inspector::draw_inspector(app, detail_area, buf);
    }
}

/// A query tab's results pane frame: the title with the paging state on its right on the top
/// border, the result tab strip on the first line inside. Returns the room left for the
/// result.
fn draw_query_frame(app: &mut App, grid_area: Rect, buf: &mut Buffer) -> Rect {
    let (title, status) = results_title(app, grid_area.width);
    let status = status.as_ref().map(|(texts, style)| (texts.as_slice(), *style));
    // Where the previous and next page marks are, for the mouse: at both ends of the right
    // side of the top border, when it is drawn with them.
    if let Some((texts, _)) = status {
        let (_, shown) = crate::widgets::title_and_status(&title, texts, grid_area.width);
        let (prev, next) = crate::icons::page_arrows(app.icons_on());
        if let Some(s) = shown.filter(|s| s.starts_with(prev) && s.ends_with(next)) {
            let w = crate::text::width(&s) as u16 + 2;
            let start = grid_area.x + grid_area.width - 1 - w;
            let (pw, nw) = (crate::text::width(prev) as u16, crate::text::width(next) as u16);
            app.layout.page_prev = Rect { x: start + 1, y: grid_area.y, width: pw, height: 1 };
            app.layout.page_next = Rect { x: start + w - 1 - nw, y: grid_area.y, width: nw, height: 1 };
        }
    }
    let rb = panel_with_status(&title, status, app.focus == Focus::Results, grid_area.width);
    let rinner = rb.inner(grid_area);
    rb.render(grid_area, buf);
    // The result tabs of the last run, the Chart, a Plan and the Messages on the first line.
    if app.strip_shown() && rinner.height > 2 {
        let line = Rect { height: 1, ..rinner };
        strip_at(app, line, theme::cur().surface, buf);
        Rect { y: rinner.y + 1, height: rinner.height - 1, ..rinner }
    } else {
        app.layout.strip = Rect::default();
        app.pointer.strip_hits.clear();
        rinner
    }
}

/// A table tab's results pane frame: the result tab strip on the top border (the tab's
/// connection on its right), and the query bar on the first line inside. Returns the room left
/// for the result.
fn draw_table_frame(app: &mut App, grid_area: Rect, buf: &mut Buffer) -> Rect {
    let th = theme::cur();
    let rb = crate::widgets::frame(app.focus == Focus::Results);
    let rinner = rb.inner(grid_area);
    rb.render(grid_area, buf);
    if app.strip_shown() && grid_area.width > 4 {
        let line = Rect { x: grid_area.x + 1, width: grid_area.width - 2, height: 1, ..grid_area };
        buf.set_string(line.x, line.y, " ".repeat(usize::from(line.width)), Style::new().bg(th.bg));
        strip_at(app, line, th.bg, buf);
    } else {
        app.layout.strip = Rect::default();
        app.pointer.strip_hits.clear();
    }
    let now = app.now();
    app.bar_settle();
    let model = (rinner.height > 2).then(|| app.bar_model()).flatten();
    // Another tab's bar (or the same tab's with another result or view) arms anew.
    let place = model.as_ref().and_then(|_| app.bar_place());
    if place != app.qbar.drawn_for {
        app.qbar.press = Default::default();
    }
    app.qbar.drawn_for = place;
    app.qbar.press.drawn(model.is_some() && app.bar_input_free(), now);
    let Some(m) = model else {
        app.qbar.last.clear();
        return rinner;
    };
    // A blank at both ends, as the grid's rows leave from the border.
    buf.set_style(Rect { height: 1, ..rinner }, Style::new().bg(th.bg));
    let line = Rect { x: rinner.x + 1, width: rinner.width.saturating_sub(2), height: 1, ..rinner };
    let (mut hits, mut cursor, mut form) = crate::widgets::qbar::draw(app, &m, line, buf);
    // Laid out otherwise: what was under the pointer is not there any more.
    if hits != app.qbar.last && matches!(app.pointer_on, Some(PointerOn::Bar(_))) {
        app.pointer_on = None;
        (hits, cursor, form) = crate::widgets::qbar::draw(app, &m, line, buf);
    }
    // The `LIMIT` field keeps the form the bar had as it opened, at that width: a form that
    // does not show the field is not kept, and a bar of another width keeps what it draws now.
    if let Some(e) = app.qbar.edit.as_mut().filter(|_| matches!(m.limit, crate::widgets::qbar::LimitM::Editing { .. }))
    {
        let w = usize::from(line.width);
        if e.hold.is_none_or(|(_, at)| at != w) {
            e.hold = cursor.map(|_| (form, w));
        }
    }
    app.qbar.last = hits.clone();
    app.layout.qbar = hits;
    if cursor.is_some() {
        app.layout.grid_prompt_cursor = cursor;
    }
    Rect { y: rinner.y + 1, height: rinner.height - 1, ..rinner }
}

/// The result tab strip on line `line` on background `bg`, drawn again when its tabs moved
/// from under the pointer.
fn strip_at(app: &mut App, line: Rect, bg: Color, buf: &mut Buffer) {
    let old_strip = std::mem::take(&mut app.pointer.strip_hits);
    app.layout.strip = line;
    draw_strip(app, line, bg, buf);
    if app.pointer.strip_hits != old_strip && matches!(app.pointer_on, Some(PointerOn::Strip(..))) {
        app.pointer_on = None;
        draw_strip(app, line, bg, buf);
    }
}

/// The result tab strip: `[Result 1]  Result 3  Changes 2  Plan  Chart  Messages`, the shown
/// one in brackets, two blanks between any two; the Changes of the shown result while it has
/// pending changes. Without a row result there is one `Result` tab (for
/// what the run said, or what is coming). Then `earlier run` when a later run returned no rows,
/// the keys that move between the tabs, and on the right what the shown rows' transaction is
/// (uncommitted, ended, rolled back), and left of it what the rows are to their edits (how many
/// changes are pending, editable, read-only and why), once an edit key resolved them. A table
/// tab names its connection right-aligned in the room the tabs leave
/// ([`strip_connection_forms`]); the keys show left of it where they still fit.
///
/// Room goes first to the transaction, then to the edits as far as the tabs' labels (whole, else
/// short) still fit, then to the tabs: the keys show only when every whole
/// label fits with them. When the whole labels do not fit, every tab shows with a short label
/// (`[1]  3  Chg2  Plan  Chart  Msgs`); when even those do not fit, the shown one, the Changes,
/// Messages and as many
/// of the shown one's neighbours as fit, `…` where some are left out (`H`/`L` reach them); at
/// last the shown one alone. `earlier run` goes first. Records where each tab is.
fn draw_strip(app: &mut App, area: Rect, bg: Color, buf: &mut Buffer) {
    let th = theme::cur();
    use crate::widgets::grid::TxMark;
    buf.set_style(area, Style::new().bg(bg));
    let t = app.tab();
    let active = |(i, view): (Option<ResultKey>, ResultView)| match (t.exec.view, i) {
        (ResultView::Rows, Some(i)) => t.exec.shown == Some(i) && matches!(t.results, Results::Rows(_)),
        (shown, None) => shown == view,
        _ => false,
    };
    let tx = match (&t.results, t.exec.view) {
        // Changes an Apply left uncommitted in it: the edits' badge says so instead.
        (Results::Rows(rs), ResultView::Rows) if rs.edit.applied.as_ref().is_some_and(|a| a.tx.is_some()) => None,
        (Results::Rows(rs), ResultView::Rows) => rs.tx,
        _ => None,
    };
    let tx = tx.map(|mark| {
        let (label, color) = match mark {
            TxMark::InTx(_) => (Label::ResultsTxOpen, th.warning),
            TxMark::Ended => (Label::ResultsTxEnded, th.fg_muted),
            TxMark::RolledBack => (Label::ResultsTxRolledBack, th.error),
        };
        (app.i18n.label(label).to_string(), color)
    });
    let tabs = t.result_tabs();
    let plan = t.exec.plan.is_some();
    // The shown result's Changes tab: its pending changes counted, or what an Apply did.
    let changes = match &t.results {
        Results::Rows(rs) => rs.edit.tab_shows(),
        _ => None,
    };
    type Item = ((Option<ResultKey>, ResultView), String);
    let labels = |short: bool| -> Vec<Item> {
        let mut v: Vec<Item> = tabs
            .iter()
            .map(|&i| {
                // Short: the number alone (`3`, `3.2`).
                let n = match i.set {
                    0 => (i.statement + 1).to_string(),
                    set => format!("{}.{}", i.statement + 1, set + 1),
                };
                ((Some(i), ResultView::Rows), if short { n } else { t.result_label(&app.i18n, i) })
            })
            .collect();
        if v.is_empty() {
            v.push(((None, ResultView::Rows), app.i18n.label(Label::ResultsTabRows).to_string()));
        }
        if let Some(shows) = changes {
            use crate::app::edit::TabShows;
            let text = match (shows, short) {
                (TabShows::Pending(count), false) => app.i18n.msg(&Msg::ResultsTabChanges { count }).to_string(),
                (TabShows::Pending(count), true) => app.i18n.msg(&Msg::ResultsTabChangesShort { count }).to_string(),
                (TabShows::Applied, false) => app.i18n.label(Label::ResultsTabApplied).to_string(),
                (TabShows::Applied, true) => app.i18n.label(Label::ResultsTabAppliedShort).to_string(),
                (TabShows::Said, false) => app.i18n.label(Label::ResultsTabChangesPlain).to_string(),
                (TabShows::Said, true) => app.i18n.label(Label::ResultsTabChangesPlainShort).to_string(),
            };
            v.push(((None, ResultView::Changes), text));
        }
        if plan {
            v.push(((None, ResultView::Plan), app.i18n.label(Label::ResultsTabPlan).to_string()));
        }
        // Named only: the chart is made when its tab is viewed.
        v.push(((None, ResultView::Chart), app.i18n.label(Label::ResultsTabChart).to_string()));
        let m = if short { Label::ResultsTabMessagesShort } else { Label::ResultsTabMessages };
        v.push(((None, ResultView::Messages), app.i18n.label(m).to_string()));
        v
    };
    let room = (area.width as usize).saturating_sub(1);
    let tx_w = tx.as_ref().map_or(0, |(text, _)| crate::text::width(text) + 2);
    let room = room.saturating_sub(tx_w);
    let full = labels(false);
    let at = full.iter().position(|(i, _)| active(*i));
    // Each label's columns: the shown one has its brackets.
    let widths = |items: &[Item]| -> Vec<usize> {
        items.iter().enumerate().map(|(k, (_, l))| crate::text::width(l) + if Some(k) == at { 2 } else { 0 }).collect()
    };
    let cost = |items: &[Item]| strip_cost(&widths(items), &(0..items.len()).collect::<Vec<_>>());
    let short = labels(true);
    // The shown rows' edits, left of the transaction: as much of it as fits beside the whole
    // labels, else beside the short ones, else its short form beside those (two blanks
    // between).
    let badge = match (&t.results, t.exec.view) {
        (Results::Rows(rs), ResultView::Rows) => [(cost(&full), false), (cost(&short), false), (cost(&short), true)]
            .into_iter()
            .find_map(|(labels_w, small)| app.edit_badge(rs, room.saturating_sub(labels_w + 3), small, bg)),
        _ => None,
    };
    let badge_w = badge.as_ref().map_or(0, |(text, _)| crate::text::width(text) + 2);
    let room = room.saturating_sub(badge_w);
    let every = |items: &[Item]| cost(items) <= room;
    let (items, shown, whole) = if every(&full) {
        let all = (0..full.len()).collect();
        (full, all, true)
    } else if every(&short) {
        let all = (0..short.len()).collect();
        (short, all, false)
    } else {
        let keep = short.iter().position(|(k, _)| k.1 == ResultView::Changes);
        let shown = strip_window(&widths(&short), at, keep, room).unwrap_or_else(|| {
            // Not even that: the shown one alone, when it fits (the transaction comes first).
            let k = at.unwrap_or(short.len() - 1);
            if widths(&short)[k] <= room { vec![k] } else { Vec::new() }
        });
        (short, shown, false)
    };
    let earlier = t.exec.kept_log.is_some().then(|| format!("· {}", app.i18n.label(Label::ResultsTabEarlier)));
    let mut hits = Vec::new();
    let mut x = area.x + 1;
    let end = area.x + area.width - ((tx_w + badge_w) as u16).min(area.width);
    let dim = Style::new().fg(th.fg_dim).bg(bg);
    let mut next = 0;
    for k in shown {
        if k > next && x < end {
            put(buf, x, area.y, "…", (end - x) as usize, dim);
            x += 3;
        }
        next = k + 1;
        let (key, label) = &items[k];
        let on = active(*key);
        let text = if on { format!("[{label}]") } else { label.clone() };
        let style = if on {
            Style::new().fg(th.accent).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(th.fg_muted).bg(bg)
        };
        let hovered = app.pointer_hover() == Some(PointerOn::Strip(key.0, key.1));
        let style = if hovered { style.patch(crate::widgets::pointer_style()) } else { style };
        // Whole labels only (H/L reach the ones left out).
        if x as usize + crate::text::width(&text) > end as usize {
            break;
        }
        let w = put(buf, x, area.y, &text, (end - x) as usize, style);
        hits.push((x, x + w, key.0, key.1));
        x += w + 2;
    }
    if let Some(e) = earlier.filter(|e| x as usize + crate::text::width(e) <= end as usize) {
        x += put(buf, x, area.y, &e, (end - x) as usize, dim) + 1;
    }
    // A table tab's connection, right-aligned in the room the labels leave: its longest form
    // that fits.
    let mut keys_end = end;
    let forms = strip_connection_forms(app, bg);
    if let Some(parts) = forms.iter().find(|parts| x as usize + parts_width(parts) < end as usize) {
        let mut at = end - parts_width(parts) as u16 - 1;
        keys_end = at.saturating_sub(1);
        for (text, style) in parts {
            at += put(buf, at, area.y, text, (end - at) as usize, *style);
        }
    }
    // The keys that move between the result tabs, at the right end when they fit after the
    // whole labels (the keys bound in the results pane, remapping included).
    if let Some(keys) = strip_keys(app).filter(|k| whole && x as usize + crate::text::width(k) + 1 < keys_end as usize)
    {
        let w = crate::text::width(&keys) as u16;
        put(buf, keys_end - w - 1, area.y, &keys, w as usize, dim);
    }
    if let Some((text, color)) = tx {
        let w = crate::text::width(&text) as u16;
        let at = (area.x + area.width).saturating_sub(w + 1).max(area.x + 1);
        let room = (area.x + area.width - at) as usize;
        put(buf, at, area.y, &text, room, Style::new().fg(color).bg(bg).add_modifier(Modifier::BOLD));
    }
    if let Some((text, style)) = badge {
        let at = end + 1;
        put(buf, at, area.y, &text, (area.x + area.width).saturating_sub(at) as usize, style);
    }
    app.pointer.strip_hits = hits;
}

/// The keys of the previous and next result tab in the results pane (`H/L`), when the pane has
/// the focus and both are bound there.
fn strip_keys(app: &App) -> Option<String> {
    // Elsewhere (the editor) these keys are the focused pane's own.
    if app.focus != Focus::Results {
        return None;
    }
    let ctx = if app.plan_shown() {
        Ctx::Plan
    } else if app.chart_shown() {
        Ctx::Chart
    } else if app.changes_shown() {
        Ctx::Changes
    } else {
        Ctx::Grid
    };
    let key = |next| {
        app.keymap.hint_keys(Action::ResultTab(next), ctx, app.enhanced_keys).map(|k| crate::keymap::keys::label(&k))
    };
    Some(format!("{}/{}", key(false)?, key(true)?))
}

/// The columns the strip's labels `shown` (of the label widths `widths`, in order) take:
/// two blanks between two of them, `…` and two blanks where some are left out before one.
fn strip_cost(widths: &[usize], shown: &[usize]) -> usize {
    let gaps = shown.iter().enumerate().filter(|(n, k)| **k > if *n == 0 { 0 } else { shown[n - 1] + 1 }).count();
    shown.iter().map(|&k| widths[k]).sum::<usize>() + 2 * shown.len().saturating_sub(1) + 3 * gaps
}

/// Which of the strip's labels (their widths `widths`, Messages last) to draw in `room` columns
/// when they do not all fit: the shown one (`at`), the Changes (`keep`) and Messages, and the
/// others nearest the shown one while they fit. The Changes are left out first when the three do
/// not fit.
/// `None` when the shown one and Messages do not fit.
fn strip_window(widths: &[usize], at: Option<usize>, keep: Option<usize>, room: usize) -> Option<Vec<usize>> {
    let last = widths.len().checked_sub(1)?;
    let at = at.unwrap_or(0);
    let mut shown = vec![at, last];
    shown.extend(keep);
    shown.sort_unstable();
    shown.dedup();
    if strip_cost(widths, &shown) > room {
        shown.retain(|k| Some(*k) != keep || *k == at);
    }
    if strip_cost(widths, &shown) > room {
        return None;
    }
    // Nearest the shown one first, alternating left and right; a side stops at the first tab
    // that does not fit.
    let mut sides = [at.checked_sub(1), (at + 1 < last).then_some(at + 1)];
    while sides.iter().any(Option::is_some) {
        for (n, side) in sides.iter_mut().enumerate() {
            let Some(k) = *side else { continue };
            let step = |k: usize| if n == 0 { k.checked_sub(1) } else { Some(k + 1).filter(|k| *k < last) };
            // The Changes kept already.
            if shown.contains(&k) {
                *side = step(k);
                continue;
            }
            let mut more = shown.clone();
            more.push(k);
            more.sort_unstable();
            if strip_cost(widths, &more) > room {
                *side = None;
                continue;
            }
            shown = more;
            *side = step(k);
        }
    }
    Some(shown)
}

/// The Messages of the last run: each statement, its number, its first line
/// and what it did (and how long it took); then the app's notes about the run.
fn draw_messages(app: &mut App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    use crate::app::runlog::StatementOutcome as O;
    buf.set_style(area, th.base());
    let log = &app.tab().exec.run;
    let mut lines: Vec<Vec<(String, Style)>> = Vec::new();
    let num_w = log.len().to_string().len();
    let sql_w = (area.width as usize / 2).clamp(12, 60);
    for (i, s) in log.statements.iter().enumerate() {
        let (text, color) = match &s.outcome {
            O::Waiting => (app.i18n.label(Label::MessagesWaiting).to_string(), th.fg_dim),
            O::Running => (app.i18n.label(Label::MessagesRunning).to_string(), th.accent),
            O::Rows { count, more: false } => {
                (app.i18n.msg(&Msg::MessagesRows { count: *count }).to_string(), th.success)
            }
            O::Rows { count, more: true } => {
                (app.i18n.msg(&Msg::MessagesRowsMore { count: *count }).to_string(), th.success)
            }
            O::Affected(n) => (app.i18n.msg(&Msg::MessagesAffected { count: *n }).to_string(), th.success),
            O::Command(tag) => (tag.clone(), th.success),
            O::Failed(e) => (app.i18n.msg(&Msg::QueryError { error: e.clone() }).to_string(), th.error),
            O::Cancelled => (app.i18n.label(Label::QueryCancelled).to_string(), th.warning),
            O::NotRun => (app.i18n.label(Label::MessagesNotRun).to_string(), th.fg_dim),
        };
        let elapsed = s.elapsed.map(|d| format!(" · {}", datarig_i18n::fmt_elapsed(d))).unwrap_or_default();
        let sql = crate::app::runlog::excerpt(&s.sql, sql_w);
        lines.push(vec![
            (format!("{:>num_w$}  ", i + 1), Style::new().fg(th.fg_muted).bg(th.bg)),
            (
                format!("{}  ", crate::text::fit(&sql, sql_w, crate::text::Align::Left)),
                Style::new().fg(th.fg).bg(th.bg),
            ),
            (format!("{text}{elapsed}"), Style::new().fg(color).bg(th.bg)),
        ]);
    }
    if log.is_empty() {
        lines.push(vec![(app.i18n.label(Label::MessagesEmpty).to_string(), Style::new().fg(th.fg_dim).bg(th.bg))]);
    }
    // A note is shown whole (why a statement failed and how to run it, a reason
    // the status bar cuts): wrapped at words, its later lines under its text. The app's own
    // notices (not about a run: launch warnings, why a database could not be opened) follow.
    let note_w = (area.width as usize).saturating_sub(4);
    for n in log.notes.iter().chain(&app.notices) {
        let color = crate::widgets::statusbar::level_color(n.level);
        for (i, l) in crate::text::wrap_words(&n.render(&app.i18n), note_w).into_iter().enumerate() {
            let text = format!("{} {l}", if i == 0 { "·" } else { " " });
            lines.push(vec![(text, Style::new().fg(color).bg(th.bg))]);
        }
    }
    let h = area.height as usize;
    let t = app.tabs.active_mut();
    let top = t.exec.messages_scroll.min(lines.len().saturating_sub(h));
    t.exec.messages_scroll = top;
    for (row, parts) in lines.iter().skip(top).take(h).enumerate() {
        let y = area.y + row as u16;
        let mut x = area.x + 1;
        let end = area.x + area.width;
        for (text, style) in parts {
            if x >= end {
                break;
            }
            x += put(buf, x, y, text, (end - x) as usize, *style);
        }
    }
}

/// The style of the profile's name on the editor's first line: its color, bold.
fn name_style(p: &datarig_core::profile::ConnectionConfig, bg: ratatui::style::Color) -> Style {
    Style::new().fg(theme::profile_color(p.display_color())).bg(bg).add_modifier(Modifier::BOLD)
}

/// How the profile's connection is encrypted, once connected: `TLS 1.3` (with a shield when
/// icons are on), `· CA only` when only the chain was checked, `· not verified` when the
/// certificate was not checked; a connection to another machine without TLS (and without a
/// tunnel) says `not encrypted` in the warning color. Nothing for an unencrypted connection to
/// this machine or through a tunnel.
fn encryption_part(
    app: &App,
    p: &datarig_core::profile::ConnectionConfig,
    bg: ratatui::style::Color,
) -> Option<(String, Style)> {
    use datarig_core::tls::{Encryption, Verified};
    let th = theme::cur();
    let c = app.conns.get(p.id).filter(|c| c.connected)?;
    let icons = app.icons_on();
    let glyph = |g: &str| if icons { format!("{g} ") } else { String::new() };
    let (text, fg) = match c.encryption? {
        Encryption::Tls { version, verified } => {
            let (g, note) = match verified {
                Verified::Full => (crate::icons::TLS_VERIFIED, None),
                Verified::Chain => (crate::icons::TLS_VERIFIED, Some(Label::ConnbarTlsCa)),
                Verified::No => (crate::icons::TLS_UNVERIFIED, Some(Label::ConnbarTlsUnverified)),
            };
            let note = note.map(|n| format!(" · {}", app.i18n.label(n))).unwrap_or_default();
            (format!("{}{}{note}", glyph(g), version.label()), th.fg_muted)
        }
        Encryption::Plain if p.exposed() => {
            (format!("{}{}", glyph(crate::icons::UNENCRYPTED), app.i18n.label(Label::ConnbarPlain)), th.warning)
        }
        Encryption::Plain | Encryption::Local => return None,
    };
    Some((format!(" · {text}"), Style::new().fg(fg).bg(bg)))
}

/// Parts of a line, each a text and its style.
type Parts = Vec<(String, Style)>;

/// How much of where a tab works the parts of its connection name ([`connection_parts`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Named {
    /// The profile, then the database with the chosen schema, or a table tab's table
    /// (`dev-pg / datarig.shop.orders`).
    Whole,
    /// The profile and a table tab's table without its database (`dev-pg / shop.orders`).
    Table,
    /// The profile alone (`dev-pg`).
    Profile,
}

/// The parts of the connection of profile `p` as the active tab's connection line shows
/// them: first where the tab works, as much of it as `named` says (the profile's icon and name
/// in its color, the database, the schema or a table tab's table), then what the line says
/// about it: where it points, its encryption, its environment (its badge, else its name) and
/// read-only. The optional parts (those starting with two blanks or ` · `) may be left out
/// where there is no room for them.
fn connection_parts(
    app: &App,
    p: &datarig_core::profile::ConnectionConfig,
    bg: ratatui::style::Color,
    named: Named,
) -> (Parts, Parts) {
    let th = theme::cur();
    let (endpoint, database, _) = p.endpoint();
    // Where the tab works: the server's answer once its session connected, else
    // the chosen database, else the profile's; then the chosen schema.
    let t = app.tab();
    let one_level = app.schema_only(Some(p.id));
    let database = match (&t.exec.context, &t.context.database) {
        // One level (MySQL): the tab's schema is its database.
        _ if one_level => t.context.schema.clone().unwrap_or(database),
        (Some((db, _)), _) => db.clone(),
        (None, Some(db)) => db.clone(),
        (None, None) => database,
    };
    let table = t.doc.table.as_ref().filter(|_| t.is_table());
    let place_db = match (table, named) {
        (_, Named::Profile) => String::new(),
        (Some(tr), _) if one_level || database.is_empty() || named == Named::Table => tr.label(),
        (Some(tr), _) => format!("{database}.{}", tr.label()),
        (None, _) => database,
    };
    let mut place = p.name.clone();
    if !place_db.is_empty() {
        place.push_str(" / ");
        place.push_str(&place_db);
    }
    // A chosen schema the server does not have on the path is marked, in the
    // warning color, for as long as that is so.
    let missing = app.schema_missing(t);
    let schema = t
        .context
        .schema
        .clone()
        .filter(|s| !s.is_empty() && !one_level && table.is_none() && named == Named::Whole)
        .map(|s| {
            let style = if missing {
                Style::new().fg(th.warning).bg(bg).add_modifier(Modifier::BOLD)
            } else {
                name_style(p, bg)
            };
            (format!(" / {s}{}", if missing { "?" } else { "" }), style)
        });
    let name = name_style(p, bg);
    let muted = Style::new().fg(th.fg_muted).bg(bg);
    let mut head: Parts = Vec::new();
    if app.icons_on() {
        head.push((crate::icons::cell(p, true), name));
    }
    head.push((place, name));
    head.extend(schema);
    let mut tail: Parts = vec![(format!("  {endpoint}"), muted)];
    tail.extend(encryption_part(app, p, bg));
    tail.extend(crate::widgets::statusbar::environment_parts(app, p.id, bg));
    if app.read_only(p.id) {
        let ro = Style::new()
            .fg(crate::app::environments::read_only_color(&th))
            .bg(th.surface_alt)
            .add_modifier(Modifier::BOLD);
        tail.push((" ".to_string(), muted));
        tail.push((format!(" {} ", crate::app::environments::read_only_badge(app)), ro));
    }
    (head, tail)
}

/// A part of the connection's line that is left out where there is no room for it.
fn optional_part(t: &str) -> bool {
    t.starts_with(" · ") || t.starts_with("  ")
}

/// The columns `parts` take.
fn parts_width(parts: &[(String, Style)]) -> usize {
    parts.iter().map(|(t, _)| crate::text::width(t)).sum()
}

/// The first line of the editor of a tab with a connection: the profile (its icon and name in
/// its color), where it points, its environment (its badge, else its name; and read-only), and
/// the key that switches the tab to another connection. A table tab names its connection in
/// its result strip instead ([`strip_connection_forms`]).
fn draw_connection_bar(app: &App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let Some(p) = app.conn() else { return };
    let bg = th.surface;
    buf.set_style(area, Style::new().bg(bg));
    let (mut parts, tail) = connection_parts(app, p, bg, Named::Whole);
    parts.extend(tail);
    let muted = Style::new().fg(th.fg_muted).bg(bg);
    let key = app
        .keymap
        .hint_keys(Action::SetTabConnection, Ctx::Nav, app.enhanced_keys)
        .map(|k| crate::keymap::keys::label(&k))
        .unwrap_or_default();
    let switch = app.i18n.msg(&Msg::ConnbarSwitch { key }).to_string();
    let right = crate::text::width(&switch) as u16 + 1;
    let room = area.width.saturating_sub(1);
    // The switch key on the right only when the connection fits whole next to it (narrow
    // panes show the connection; which-key and the help list the key).
    let left_w = parts_width(&parts);
    let left_room = if !app.tab().is_table() && left_w as u16 + right + 2 <= room { room - right - 1 } else { room };
    // Too narrow for all of it: the environment's name goes first, then the endpoint, so where the
    // tab works and the read-only badge stay (the place grew a database and schema).
    while parts_width(&parts) > left_room as usize {
        let Some(i) = parts.iter().rposition(|(t, _)| optional_part(t)) else { break };
        parts.remove(i);
    }
    let mut x = area.x + 1;
    for (text, style) in &parts {
        let used = x - area.x - 1;
        if used >= left_room {
            break;
        }
        x += put(buf, x, area.y, text, (left_room - used) as usize, *style);
    }
    if left_room < room {
        put(buf, area.x + area.width - right, area.y, &switch, right as usize, muted);
    }
}

/// A table tab's connection as its result strip names it on the right, from the longest form
/// to the shortest: the whole line a query tab's editor shows (`dev-pg /
/// datarig.shop.orders  127.0.0.1:55432`), its optional parts left out one by one from the
/// right (the environment's name, the encryption, the endpoint); then the table without its
/// database (`dev-pg / shop.orders`) and then the profile alone (`dev-pg`), each with the
/// environment's badge and the read-only badge; then the profile's name alone. None on another
/// tab, or without a connection.
fn strip_connection_forms(app: &App, bg: ratatui::style::Color) -> Vec<Parts> {
    let Some(p) = app.conn().filter(|_| app.tab().is_table()) else { return Vec::new() };
    let (head, tail) = connection_parts(app, p, bg, Named::Whole);
    let mut parts = [head, tail].concat();
    let mut forms = vec![parts.clone()];
    while let Some(i) = parts.iter().rposition(|(t, _)| optional_part(t)) {
        parts.remove(i);
        forms.push(parts.clone());
    }
    for named in [Named::Table, Named::Profile] {
        let (head, mut tail) = connection_parts(app, p, bg, named);
        tail.retain(|(t, _)| !optional_part(t));
        forms.push([head, tail].concat());
    }
    forms.push(connection_parts(app, p, bg, Named::Profile).0);
    forms.dedup_by(|a, b| a.iter().map(|(t, _)| t).eq(b.iter().map(|(t, _)| t)));
    forms
}

/// The results pane's title and, on its right in parentheses, where the pages are:
/// `Results · rows 501–1,000` ─── `‹ (page 2 / ? · 23s) ›`. The page and the pages: exact once
/// the result is complete or counted, `~` from a table tab's estimate in the explorer's
/// statistics, else `?` with the key that counts them (`page 2 / ? · # count`). Then the state
/// of the result's portal: the countdown to its idle close, `in tx` inside the user's
/// transaction (never closed for being idle), `paging` when the environment never closes it,
/// `paging closed`, `fetching stopped`, `counting…`, and the count once known. `‹` and `›`
/// (Nerd Font carets with icons on) are the previous and next page for the mouse. A complete
/// result of one page shows nothing there.
/// The count key's hint goes first: it is offered only where the title stays whole beside it
/// in a pane `width` columns wide. Returns the title, and the texts of the right side from the
/// longest to the shortest (the shortest is the state alone, without the marks) with their
/// style.
fn results_title(app: &App, width: u16) -> (datarig_i18n::Localized, Option<(Vec<String>, Style)>) {
    let th = theme::cur();
    let t = app.tab();
    if let (ResultView::Plan, Some(p)) = (t.exec.view, &t.exec.plan) {
        let view = app.i18n.label(p.view.label()).to_string();
        return (app.i18n.msg(&Msg::PanePlanTitle { view }), None);
    }
    if let (ResultView::Chart, Some(c), Results::Rows(_)) = (t.exec.view, &t.exec.chart, &t.results) {
        let kind = app.i18n.label(crate::widgets::chart::kind_label(c.spec.kind)).to_string();
        return (app.i18n.msg(&Msg::PaneChartTitle { kind }), None);
    }
    let Results::Rows(rs) = &t.results else { return (app.i18n.label(Label::PaneResultsTitle), None) };
    if t.exec.view == ResultView::Messages {
        return (app.i18n.label(Label::PaneResultsTitle), None);
    }
    let size = app.page_size.max(1);
    let len = rs.rows.len();
    let win = t.grid.window(len);
    let paged = rs.more || len > size;
    let title = if paged && !win.is_empty() {
        // The rows read: the new rows after them are not numbered.
        let (from, to) = (fmt_count(win.start as u64 + 1), fmt_count(win.end.min(len) as u64));
        app.i18n.msg(&Msg::PaneResultsRange { from, to })
    } else {
        app.i18n.msg(&Msg::PaneResultsRows { count: len as u64 })
    };
    // The portal belongs to the last statement of the rows' run.
    let answer = t.exec.shown.is_some() && t.exec.shown == t.answer_index();
    let paging = if answer { t.exec.paging } else { Paging::None };
    let warn = Style::new().fg(th.warning).bg(th.bg);
    let muted = Style::new().fg(th.fg_muted).bg(th.bg);
    let mut states: Vec<String> = Vec::new();
    let mut style = muted;
    let counting = t.exec.running.is_some_and(|r| r.count);
    if t.exec.running.is_some_and(|r| r.estimate) {
        states.push(app.i18n.label(Label::ResultsTitleEstimating).to_string());
    } else if counting {
        states.push(app.i18n.label(Label::ResultsTitleCounting).to_string());
    }
    match (paging, app.paging_left()) {
        (Paging::Open { in_block: true, .. }, _) => states.push(app.i18n.label(Label::ResultsTitleInTx).to_string()),
        (Paging::Open { .. }, Some(d)) => {
            states.push(crate::app::paging::fmt_left(d));
            style = warn;
        }
        (Paging::Open { .. }, None) => states.push(app.i18n.label(Label::ResultsTitlePaging).to_string()),
        // Nothing held on the server: the next page runs the statement again, or there is none.
        (Paging::Released, _) if rs.more && app.can_run_again() => {
            states.push(app.i18n.label(Label::ResultsTitlePagingNoHold).to_string());
        }
        (Paging::Released, _) if rs.more => {
            states.push(app.i18n.label(Label::ResultsTitleFirstPageOnly).to_string());
            style = warn;
        }
        (Paging::ClosedIdle | Paging::Replaced | Paging::Interrupted, _) if rs.more => {
            states.push(app.i18n.label(Label::ResultsTitlePagingClosed).to_string());
            style = warn;
        }
        (Paging::Stopped, _) => {
            states.push(app.i18n.label(Label::ResultsTitlePagingStopped).to_string());
            style = warn;
        }
        _ => {}
    }
    if let (Some(n), true) = (rs.counted, rs.more) {
        let m = if rs.counted_now {
            Msg::ResultsTitleCountedNow { count: n }
        } else {
            Msg::ResultsTitleCounted { count: n }
        };
        states.push(app.i18n.msg(&m).to_string());
    }
    // A table tab's rows stopped at its cap: said, as no page follows.
    let cap = app.table_query(t.id).and_then(|q| q.shown.as_ref()).and_then(|q| q.limit);
    if let Some(n) = cap.filter(|&n| answer && len as u64 >= n) {
        states.push(app.i18n.msg(&Msg::ResultsTitleLimit { limit: fmt_count(n) }).to_string());
    }
    if !paged && states.is_empty() {
        return (title, None);
    }
    let page = (win.start / size + 1).to_string();
    // A table's estimate holds only while the rows fetched do not contradict it (an estimate
    // of 0 rows, or below the rows here, is stale: it would read `page 5 / ~3`).
    // The planner's estimate of filtered rows likewise, said as the planner's.
    let estimate = app.table_estimate(t).filter(|&n| n > 0 && n >= len as u64);
    let planner = rs.planner.filter(|&n| n > 0 && n >= len as u64);
    let pages_of = |n| fmt_count(crate::app::paging::pages(n, size));
    let (pages, unknown, planned) = match (rs.total(), estimate, planner) {
        (Some(n), _, _) => (pages_of(n), false, false),
        (None, Some(n), _) => (format!("~{}", pages_of(n)), false, false),
        (None, None, Some(n)) => (format!("~{}", pages_of(n)), false, true),
        (None, None, None) => ("?".to_string(), true, false),
    };
    // Unknown pages say which key counts the rows, when they can be counted.
    let count_key = (unknown && !counting && app.may_count())
        .then(|| app.keymap.hint_keys(Action::CountRows, Ctx::Grid, app.enhanced_keys))
        .flatten()
        .map(|k| crate::keymap::keys::label(&k));
    let (prev, next) = crate::icons::page_arrows(app.icons_on());
    let with_states =
        |label: String| std::iter::once(label).chain(states.iter().cloned()).collect::<Vec<_>>().join(" · ");
    let hinted = count_key.map(|key| {
        let long = app.i18n.msg(&Msg::ResultsTitlePageCount { page: page.clone(), key });
        format!("{prev} ({}) {next}", with_states(long.to_string()))
    });
    // As `title_and_status` lays them out: the title, a blank and the text, each with its gaps.
    let title_w = crate::text::width(&title.to_string());
    let whole = |text: &str| title_w + crate::text::width(text) + 5 <= (width as usize).saturating_sub(2);
    let hinted = hinted.filter(|h| whole(h));
    let long = if planned {
        app.i18n.msg(&Msg::ResultsTitlePagePlanner { page: page.clone(), pages: pages.clone() })
    } else {
        app.i18n.msg(&Msg::ResultsTitlePage { page: page.clone(), pages: pages.clone() })
    };
    let short = if planned {
        app.i18n.msg(&Msg::ResultsTitlePagePlannerShort { page, pages })
    } else {
        app.i18n.msg(&Msg::ResultsTitlePageShort { page, pages })
    };
    let full = with_states(long.to_string());
    let brief = std::iter::once(short.to_string()).chain(states.first().cloned()).collect::<Vec<_>>().join(" · ");
    let least = states.first().cloned().unwrap_or_else(|| short.to_string());
    // Narrower: the arrows go before the page number does, then the state before the page
    // number (the line below the rows says a closed portal too).
    let texts = hinted.into_iter().chain([
        format!("{prev} ({full}) {next}"),
        format!("{prev} ({brief}) {next}"),
        format!("({brief})"),
        format!("{prev} ({short}) {next}"),
        format!("({short})"),
        format!("({least})"),
    ]);
    (title, Some((texts.collect(), style)))
}

/// Launch messages (migration, key map problems, an unknown profile, a config error) from line
/// `y` down to `bottom`, wrapped at words; returns the next free line.
fn draw_notices(app: &App, x: u16, mut y: u16, w: usize, bottom: u16, buf: &mut Buffer) -> u16 {
    let th = theme::cur();
    for n in &app.notices {
        for l in wrap_words(&n.render(&app.i18n), w) {
            if y >= bottom {
                return y;
            }
            put(buf, x, y, &l, w, Style::new().fg(crate::widgets::statusbar::level_color(n.level)).bg(th.bg));
            y += 1;
        }
    }
    y
}

/// The first line of the editor of a tab without a connection: why, and the key that picks
/// one (a profile that is not among the profiles says so: the config may be unreadable), or
/// with no profile at all the key that adds one.
fn draw_unbound_banner(app: &App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let key = |a: Action| {
        app.keymap.hint_keys(a, Ctx::Nav, app.enhanced_keys).map(|k| crate::keymap::keys::label(&k)).unwrap_or_default()
    };
    let text = if app.tab().doc.kept_profile.is_some() {
        app.i18n.msg(&Msg::BannerUnknownProfile { key: key(Action::SetTabConnection) })
    } else if app.profiles.is_empty() {
        app.i18n.msg(&Msg::BannerNoProfiles { key: key(Action::NewProfile) })
    } else {
        app.i18n.msg(&Msg::BannerUnbound { key: key(Action::SetTabConnection) })
    };
    let style = Style::new().fg(th.bg).bg(th.warning).add_modifier(Modifier::BOLD);
    buf.set_style(area, style);
    let mark = crate::icons::warning(app.icons_on());
    put(buf, area.x + 1, area.y, &format!("{mark} {text}"), area.width.saturating_sub(2) as usize, style);
}

/// The workspace without a tab (profiles exist): how to open one — pick a connection in the
/// explorer or quick connect — with the keys, and the launch messages.
fn draw_empty(app: &mut App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let block = panel(&app.i18n.label(Label::EmptyTitle), false, area.width);
    let inner = block.inner(area);
    block.render(area, buf);
    let x = inner.x + 2;
    let w = (inner.width as usize).saturating_sub(4);
    let bottom = inner.y + inner.height;
    let mut y = inner.y + 1;
    let keys = |a: Action| {
        app.keymap
            .hint_keys(a, Ctx::Explorer, app.enhanced_keys)
            .map(|k| crate::keymap::keys::label(&k))
            .unwrap_or_default()
    };
    let bold = Style::new().fg(th.fg).bg(th.bg).add_modifier(Modifier::BOLD);
    put(buf, x, y, &app.i18n.label(Label::EmptyHeadline), w, bold);
    y += 1;
    let pick = app.i18n.msg(&Msg::EmptyPick { key: keys(Action::QuickConnect) });
    for l in wrap_words(&pick, w) {
        put(buf, x, y, &l, w, Style::new().fg(th.fg_muted).bg(th.bg));
        y += 1;
    }
    y += 1;
    let entries = [
        (keys(Action::Explorer(crate::app::action::ExplorerAction::Activate)), app.i18n.label(Label::EmptyConnect)),
        (keys(Action::QuickConnect), app.i18n.label(Label::EmptyQuick)),
        (keys(Action::NewTab), app.i18n.label(Label::EmptyNewTab)),
        (keys(Action::ReopenTab), app.i18n.label(Label::EmptyReopen)),
        (keys(Action::NewProfile), app.i18n.label(Label::WelcomeNew)),
        (keys(Action::Help), app.i18n.label(Label::WelcomeHelp)),
        (keys(Action::OpenCommands), app.i18n.label(Label::WelcomeCommands)),
    ];
    let key_w = entries.iter().map(|(k, _)| crate::text::width(k)).max().unwrap_or(0).min(w / 2);
    for (k, label) in &entries {
        if y >= bottom {
            return;
        }
        put(buf, x, y, k, key_w, Style::new().fg(th.accent_warm).bg(th.bg).add_modifier(Modifier::BOLD));
        let lx = x + key_w as u16 + 2;
        put(buf, lx, y, label, w.saturating_sub(key_w + 2), Style::new().fg(th.fg).bg(th.bg));
        y += 1;
    }
    y += 1;
    y = draw_tip(app, Place::NoTab, x, y, w, bottom, buf);
    draw_notices(app, x, y, w, bottom, buf);
}

/// The tip of `place` from line `y` down to `bottom`, dim and wrapped at words, then a blank
/// line; returns the next free line (`y` without a tip).
fn draw_tip(app: &App, place: Place, x: u16, mut y: u16, w: usize, bottom: u16, buf: &mut Buffer) -> u16 {
    let Some(text) = app.tip_line(place) else { return y };
    let th = theme::cur();
    for l in wrap_words(&text, w) {
        if y >= bottom {
            return y;
        }
        put(buf, x, y, &l, w, Style::new().fg(th.fg_dim).bg(th.bg));
        y += 1;
    }
    y + 1
}

/// The welcome panel (no profile yet, no tab): what datarig is, and the keys that get
/// started (new connection, a console without one, paste a URL, keyboard help).
fn draw_welcome(app: &mut App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let block = panel(&app.i18n.label(Label::WelcomeTitle), app.focus != Focus::Tree, area.width);
    let inner = block.inner(area);
    block.render(area, buf);
    let x = inner.x + 2;
    let w = (inner.width as usize).saturating_sub(4);
    let bottom = inner.y + inner.height;
    let mut y = inner.y + 1;
    // The name as text, icons on or off.
    let name = Style::new().fg(th.accent).bg(th.bg).add_modifier(Modifier::BOLD);
    put(buf, x, y, "datarig", w, name);
    y += 1;
    for l in wrap_words(&app.i18n.label(Label::WelcomeTagline), w) {
        put(buf, x, y, &l, w, Style::new().fg(th.fg_muted).bg(th.bg));
        y += 1;
    }
    y += 1;
    put(
        buf,
        x,
        y,
        &app.i18n.label(Label::WelcomeEmpty),
        w,
        Style::new().fg(th.fg).bg(th.bg).add_modifier(Modifier::BOLD),
    );
    y += 2;
    let keys = |a: Action| {
        app.keymap
            .hint_keys(a, Ctx::Welcome, app.enhanced_keys)
            .map(|k| crate::keymap::keys::label(&k))
            .unwrap_or_default()
    };
    if app.onboarding_shown() {
        return draw_first_steps(app, x, y, w, bottom, buf);
    }
    let entries = [
        (keys(Action::NewProfile), app.i18n.label(Label::WelcomeNew)),
        (keys(Action::NewTab), app.i18n.label(Label::WelcomeNewConsole)),
        (keys(Action::Help), app.i18n.label(Label::WelcomeHelp)),
        (keys(Action::OpenCommands), app.i18n.label(Label::WelcomeCommands)),
        (keys(Action::Quit), app.i18n.label(Label::WelcomeQuit)),
    ];
    let key_w = entries.iter().map(|(k, _)| crate::text::width(k)).max().unwrap_or(0).min(w / 2);
    for (k, label) in &entries {
        if y >= bottom {
            return;
        }
        put(buf, x, y, k, key_w, Style::new().fg(th.accent_warm).bg(th.bg).add_modifier(Modifier::BOLD));
        let lx = x + key_w as u16 + 2;
        put(buf, lx, y, label, w.saturating_sub(key_w + 2), Style::new().fg(th.fg).bg(th.bg));
        y += 1;
    }
    if y < bottom {
        put(buf, x, y, &app.i18n.label(Label::WelcomePaste), w, Style::new().fg(th.fg_muted).bg(th.bg));
    }
    y += 2;
    draw_notices(app, x, y, w, bottom, buf);
}

/// The welcome panel's first steps (tips on, not dismissed): each with its mark (taken or not)
/// and its key, then the key that hides the steps, the new console, commands and quit keys and
/// the paste line, from line `y` down.
fn draw_first_steps(app: &App, x: u16, mut y: u16, w: usize, bottom: u16, buf: &mut Buffer) {
    let th = theme::cur();
    let on = app.icons_on();
    let title = Style::new().fg(th.fg).bg(th.bg).add_modifier(Modifier::BOLD);
    put(buf, x, y, &app.i18n.label(Label::OnboardingTitle), w, title);
    y += 1;
    let mut rows: Vec<(Option<bool>, String, String)> = STEPS
        .iter()
        .map(|s| (Some(app.step_done(s)), app.key_for(s.action, s.ctx), app.i18n.label(s.label).to_string()))
        .collect();
    // The key that hides the steps, under them (its label muted).
    let dismiss = rows.len();
    for (a, label) in [
        (Action::DismissOnboarding, Label::OnboardingDismiss),
        (Action::NewTab, Label::WelcomeNewConsole),
        (Action::OpenCommands, Label::WelcomeCommands),
        (Action::Quit, Label::WelcomeQuit),
    ] {
        rows.push((None, app.key_for(a, Ctx::Welcome), app.i18n.label(label).to_string()));
    }
    let mark_w = crate::text::width(crate::icons::step(false, on));
    let key_w = rows.iter().map(|(_, k, _)| crate::text::width(k)).max().unwrap_or(0).min(w / 2);
    for (i, (done, k, label)) in rows.iter().enumerate() {
        if y >= bottom {
            return;
        }
        let mut lx = x;
        // Cut at the panel's edge however narrow it is.
        let room = |lx: u16| w.saturating_sub(usize::from(lx - x));
        if let Some(done) = *done {
            let color = if done { th.success } else { th.fg_dim };
            put(buf, lx, y, crate::icons::step(done, on), mark_w.min(w), Style::new().fg(color).bg(th.bg));
        }
        lx = lx.saturating_add(mark_w as u16 + 1).min(x + w as u16);
        let key_style = Style::new().fg(th.accent_warm).bg(th.bg).add_modifier(Modifier::BOLD);
        put(buf, lx, y, k, key_w.min(room(lx)), key_style);
        lx = lx.saturating_add(key_w as u16 + 2).min(x + w as u16);
        let fg = if i == dismiss { th.fg_muted } else { th.fg };
        put(buf, lx, y, label, room(lx), Style::new().fg(fg).bg(th.bg));
        y += 1;
    }
    if y < bottom {
        put(buf, x, y, &app.i18n.label(Label::WelcomePaste), w, Style::new().fg(th.fg_muted).bg(th.bg));
    }
    y += 2;
    draw_notices(app, x, y, w, bottom, buf);
}

/// The line under the grid while its search has something to show: `/` and the prompt's input
/// (the terminal's cursor in it) or the pattern of the search that is on, and on the right
/// where the cursor is among the matches.
fn draw_search_strip(app: &mut App, strip: &crate::app::grid_search::Strip, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let style = Style::new().fg(th.fg).bg(th.surface);
    buf.set_style(area, style);
    // `/` at the second column, then the pattern (and the cursor after it while typed), then
    // the status at the right: the count with the first note that fits, the count alone, and
    // (while typed) nothing, so the pattern keeps its room first.
    let room = (area.width as usize).saturating_sub(3);
    let typing = strip.pattern.is_none();
    let need = strip.text_width + usize::from(typing);
    // Each option: the count and a note (whether it is a warning).
    let mut options: Vec<(String, Option<&(String, bool)>)> = strip
        .notes
        .iter()
        .map(|n| (if strip.count.is_empty() { n.0.clone() } else { format!("{} {}", strip.count, n.0) }, Some(n)))
        .collect();
    options.push((strip.count.clone(), None));
    let (status, note) = options
        .iter()
        .find(|(s, _)| !s.is_empty() && need + 2 + width(s) <= room && width(s) <= room.saturating_sub(4))
        .cloned()
        .unwrap_or_else(|| if typing { (String::new(), None) } else { (strip.count.clone(), None) });
    let status = clip(&status, room.saturating_sub(4));
    let status_w = width(&status);
    let x = area.x + 1;
    buf.set_stringn(x, area.y, strip.mark.to_string(), 1, style.fg(th.accent));
    let input_w = room.saturating_sub(status_w + usize::from(status_w > 0) * 2);
    let input = Rect { x: x + 1, y: area.y, width: input_w as u16, height: 1 };
    match &strip.pattern {
        Some(p) => {
            buf.set_stringn(input.x, input.y, clip(p, input_w), input_w, style);
        }
        // A pattern longer than its room: each end it is cut at is marked, never silently left
        // out. Drawn first with a column kept for each mark, then again with the room of the
        // ends it is really cut at.
        None if need > input_w && input_w > 2 => {
            let inner = Rect { x: input.x + 1, width: input.width - 2, ..input };
            let (left, right) = app.draw_grid_prompt(inner, buf, style).map_or((false, false), |(_, cut)| cut);
            let drawn =
                Rect { x: input.x + u16::from(left), width: input.width - u16::from(left) - u16::from(right), ..input };
            buf.set_stringn(input.x, input.y, " ".repeat(input_w), input_w, style);
            if let Some((cx, _)) = app.draw_grid_prompt(drawn, buf, style) {
                app.layout.grid_prompt_cursor = Some((cx, area.y));
            }
            let mark = style.fg(th.fg_muted);
            if left {
                buf.set_stringn(input.x, input.y, "\u{2026}", 1, mark);
            }
            if right {
                buf.set_stringn(input.x + input.width - 1, input.y, "\u{2026}", 1, mark);
            }
        }
        None => {
            if let Some((cx, _)) = app.draw_grid_prompt(input, buf, style) {
                app.layout.grid_prompt_cursor = Some((cx, area.y));
            }
        }
    }
    if status_w > 0 {
        let sx = area.x + area.width - 1 - status_w as u16;
        buf.set_stringn(sx, area.y, &status, status_w, Style::new().fg(th.fg_muted).bg(th.surface));
        // A note about the paging in the warning's color, as the paging line has it.
        if let Some((n, true)) = note {
            let nw = width(n).min(status_w);
            let nx = area.x + area.width - 1 - nw as u16;
            buf.set_style(Rect { x: nx, y: area.y, width: nw as u16, height: 1 }, Style::new().fg(th.warning));
        }
    }
}

pub(crate) fn draw_results(app: &mut App, area: Rect, buf: &mut Buffer) {
    let th = theme::cur();
    let msg_line = |buf: &mut Buffer, text: &str, color| {
        for (i, l) in wrap(text, area.width as usize).iter().take(area.height as usize).enumerate() {
            buf.set_stringn(
                area.x + 1,
                area.y + i as u16,
                l,
                area.width.saturating_sub(1) as usize,
                Style::new().fg(color).bg(th.bg),
            );
        }
    };
    // The keys on the bar: the grid's cursor and selection look as they do with another pane
    // focused, so one thing at a time reads as focused.
    let focused = app.focus == Focus::Results && !app.bar_focused() && !app.bar_editing();
    // The key marks of the result's columns, from the profile's key cache (none while it is
    // not known).
    let keys = Some(app.tab_keys(app.tab()));
    let marks: Vec<datarig_core::driver::KeyMarks> = match &app.tab().results {
        Results::Rows(rs) => {
            rs.columns.iter().map(|c| keys.map(|k| k.marks(c.meta.origin.as_ref())).unwrap_or_default()).collect()
        }
        _ => Vec::new(),
    };
    let invalid = app.shown_invalid();
    // What new rows' cells left to their default show, by column (while there are new rows of
    // a resolved table).
    let defaults: Vec<Option<datarig_core::edit::DefaultShown>> = match &app.tab().results {
        Results::Rows(rs) if !rs.edit.batch.drafts().is_empty() => match &rs.edit.target {
            crate::app::edit::Target::Ready(t) => match app.tab_dialect(app.tab().id) {
                Some(d) => {
                    t.columns.iter().map(|c| c.as_ref().map(|c| datarig_core::edit::default_shown(&c.column, d))).collect()
                }
                None => Vec::new(),
            },
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    // A table tab's headers: how its query sorts and filters the rows shown, and the sort zones.
    let heads = app.table_head_marks(app.tab().id);
    // Every column hidden: what shows them again, said where the grid would be.
    let open =
        app.key_for(crate::app::action::Action::Table(crate::app::table_filter::TableAction::EditFilter), Ctx::Grid);
    let all_hidden = app.i18n.msg(&Msg::TableAllHidden { open }).to_string();
    let look = crate::widgets::grid::Look {
        marks: &marks,
        icons: app.icons_on(),
        invalid: invalid.as_deref(),
        defaults: &defaults,
        heads: &heads,
        sort_zone: app.tab().is_table(),
        all_hidden: &all_hidden,
        peek_here: focused && app.peek_on_key(),
    };
    let text_plan = app.text_plan_hint();
    let paging_note = app.paging_note();
    // A table tab whose query's run brought no rows (refused, cancelled, its session gone) holds
    // the rows of an earlier one: dimmed, and said in place of a note about the paging (never
    // shown as that query's answer).
    let unapplied = match app.tab().results {
        Results::Rows(_) => app.tab().doc.table_query.as_ref().and_then(|q| q.failure()).map(|f| f.how),
        _ => None,
    };
    let paging_note = match unapplied {
        Some(how) => {
            use crate::app::table_query::Unapplied;
            let (long, short) = match how {
                Unapplied::Refused => (Label::TableFilterFailedRows, Label::TableFilterFailedShort),
                Unapplied::Cancelled => (Label::TableFilterCancelledRows, Label::TableFilterCancelledShort),
                Unapplied::Ended => (Label::TableFilterUnappliedRows, Label::TableFilterUnappliedShort),
            };
            Some((app.i18n.label(long), app.i18n.label(short)))
        }
        None => paging_note,
    };
    // A refusal of the filter the user wrote, while it stands: said whole under the grid
    // (the status bar may cut it), first among the notes; nothing was sent for it.
    let refusal = match app.tab().results {
        Results::Rows(_) => app.tab().doc.table_query.as_ref().and_then(|q| q.refusal.as_ref()),
        _ => None,
    };
    let refused = refusal.is_some();
    let paging_note = match refusal {
        Some(r) => {
            let short = match r.field {
                crate::app::table_query::Field::Where => Label::TableFilterRefusedShort,
                crate::app::table_query::Field::Order => Label::TableOrderRefusedShort,
                crate::app::table_query::Field::Limit => Label::TableLimitRefusedShort,
            };
            Some((r.notice.render(&app.i18n), app.i18n.label(short)))
        }
        None => paging_note,
    };
    // The grid's search: its prompt or the search that is on, on the line under the grid; a
    // note about the paging goes on that line too, first among what is not searched.
    let mut strip = app.grid_search_strip().filter(|_| area.height > 3);
    if let (Some(s), Some((long, short))) = (strip.as_mut(), &paging_note) {
        let notes = vec![(long.to_string(), true), (short.to_string(), true)];
        s.notes = crate::app::grid_search::with_new_rows(notes, s.new_rows.as_deref());
    }
    app.layout.grid_area = area;
    // Where the grid's cells were before this frame: laid out otherwise (scrolled, another
    // result), the cell under the pointer is not there any more.
    let grid_was = |t: &crate::app::Tab| {
        let at = |g: &crate::widgets::grid::GridState| (g.top, g.x_off, g.data_y, g.hit_cols.clone());
        let id = if let Results::Rows(rs) = &t.results { Some(rs.id) } else { None };
        // A peek moves the rows below it down, and has cells of its own.
        let gap = t.grid.gap.filter(|g| g.height > 0).map(|g| (g.y, g.height));
        let peek = t.peek.as_deref().and_then(|p| Some((p.rows()?.id, at(&p.grid))));
        (id, at(&t.grid), gap, peek)
    };
    let before = grid_was(app.tab());
    // A peek below the grid's row: the lines it asks of the grid.
    let gap =
        app.tab().peek.as_deref().map(|p| crate::widgets::grid::Gap::new(p.anchor, p.body(&app.i18n, area.width)));
    app.tabs.active_mut().grid.gap = gap;
    let t = app.tabs.active_mut();
    match &mut t.results {
        Results::Empty => {
            // A run on its way says so; a table tab not run yet (restored): nothing was sent;
            // the run key loads it.
            let t = if t.exec.running.is_some() {
                app.i18n.label(Label::ResultsRunning)
            } else if t.is_table() {
                app.i18n.msg(&Msg::TableNotLoaded { run: app.run_key().into() })
            } else {
                app.i18n.msg(&Msg::ResultsEmpty { run: app.run_key().into() })
            };
            msg_line(buf, &t, th.fg_dim);
            let lines = wrap(&t, area.width as usize).len() as u16;
            let w = area.width.saturating_sub(1) as usize;
            let bottom = area.y + area.height;
            let place = if app.tab().exec.running.is_some() { Place::Running } else { Place::EmptyResults };
            let y = match app.tab().is_table() {
                true => area.y + lines + 1,
                false => draw_tip(app, place, area.x + 1, area.y + lines + 1, w, bottom, buf),
            };
            draw_notices(app, area.x + 1, y, w, bottom, buf);
        }
        Results::Rows(rs) if strip.is_some() => {
            let grid = Rect { height: area.height - 1, ..area };
            crate::widgets::grid::render(rs, &mut t.grid, grid, buf, &app.i18n, focused, look);
        }
        Results::Rows(rs) if area.height > 3 && paging_note.is_some() => {
            let text = paging_note.as_ref().map(|(long, _)| long.to_string()).unwrap_or_default();
            let w = area.width.saturating_sub(1) as usize;
            // A refusal is wrapped (up to three lines, the grid keeping three); a note about the
            // paging is one line.
            let lines = match refused {
                true => {
                    let most = usize::from(area.height - 3).clamp(1, 3);
                    let mut lines = wrap_words(&text, w);
                    if lines.len() > most {
                        lines.truncate(most);
                        if let Some(last) = lines.last_mut() {
                            *last = clip(&format!("{last}\u{2026}"), w);
                        }
                    }
                    lines
                }
                false => vec![clip(&text, w)],
            };
            let n = lines.len().max(1) as u16;
            let grid = Rect { height: area.height - n, ..area };
            crate::widgets::grid::render(rs, &mut t.grid, grid, buf, &app.i18n, focused, look);
            let y0 = area.y + area.height - n;
            buf.set_style(Rect { y: y0, height: n, ..area }, Style::new().bg(th.surface));
            for (i, line) in lines.iter().enumerate() {
                buf.set_stringn(area.x + 1, y0 + i as u16, line, w, Style::new().fg(th.warning).bg(th.surface));
            }
        }
        // A text plan: the line below its rows offers to view it as a plan.
        Results::Rows(rs) if area.height > 3 && text_plan.is_some() => {
            let grid = Rect { height: area.height - 1, ..area };
            crate::widgets::grid::render(rs, &mut t.grid, grid, buf, &app.i18n, focused, look);
            let y = area.y + area.height - 1;
            buf.set_style(Rect { y, height: 1, ..area }, Style::new().bg(th.surface));
            let w = area.width.saturating_sub(1) as usize;
            let text = text_plan.unwrap_or_default();
            buf.set_stringn(area.x + 1, y, clip(&text, w), w, Style::new().fg(th.fg_dim).bg(th.surface));
        }
        Results::Rows(rs) => crate::widgets::grid::render(rs, &mut t.grid, area, buf, &app.i18n, focused, look),
        Results::Message(m) => msg_line(buf, &m.render(&app.i18n), th.success),
        Results::Error(e) => {
            // In a run of several statements: which one failed.
            let log = &t.exec.run;
            let msg = match log.failed().filter(|_| log.several()) {
                Some((i, error)) => Msg::QueryStepFailed {
                    step: (i + 1).to_string(),
                    total: log.len().to_string(),
                    sql: crate::app::runlog::excerpt(&log.statements[i].sql, 40),
                    error: error.to_string(),
                },
                None => Msg::QueryError { error: e.clone() },
            };
            msg_line(buf, &app.i18n.msg(&msg), th.error)
        }
        Results::Cancelled => msg_line(buf, &app.i18n.label(Label::QueryCancelled), th.warning),
    }
    draw_peek(app, area, buf);
    if unapplied.is_some() {
        let below = strip.is_some() || (area.height > 3 && paging_note.is_some());
        let grid = Rect { height: area.height - u16::from(below), ..area };
        buf.set_style(grid, Style::new().fg(th.fg_dim).add_modifier(Modifier::DIM));
    }
    if let Some(strip) = &strip {
        draw_search_strip(app, strip, Rect { y: area.y + area.height - 1, height: 1, ..area }, buf);
    }
    // The matches of the grid's search on screen: the whole cell tinted (a value may be cut
    // where it matches), the cursor's own match apart.
    let t = app.tab();
    if let Results::Rows(rs) = &t.results
        && let Some(m) = t.find.shown(rs)
        && t.exec.view == ResultView::Rows
    {
        let g = &t.grid;
        let len = rs.rows.len();
        let shown = g.top..(g.top + g.page_rows).min(g.window(len).end);
        let mut lookups = 0;
        for r in shown {
            for &(_, _, c) in &g.hit_cols {
                lookups += 1;
                if !m.has(r, c) {
                    continue;
                }
                // The cursor of an unfocused grid keeps its own look, as a selected range keeps
                // its background (a match there is underlined only).
                let style = if (r, c) == (g.row, g.col) {
                    if !focused {
                        continue;
                    }
                    th.grid_match_current
                } else if g.in_range((r, c), len, rs.columns.len()) {
                    Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    th.grid_match
                };
                if let Some(cell) = g.cell_rect(r, c, len) {
                    buf.set_style(cell.intersection(area), style);
                }
            }
        }
        app.count_grid_lookups(lookups);
    }
    // The cell editor over its cell, its text where the cell's is (after the cell's pad), in the
    // look of the grid's search prompt (the terminal's cursor in it).
    let t = app.tabs.active_mut();
    if let (Results::Rows(rs), Some(e)) = (&t.results, t.cell_edit.as_mut())
        && e.result == rs.id
        && e.lines.is_none()
        && let Some((row, col)) = e.shown_at(rs)
        && let Some(cell) = t.grid.cell_rect(row, col, rs.rows.len())
    {
        let style = Style::new().fg(th.fg).bg(th.surface);
        buf.set_style(cell, style);
        buf.set_stringn(cell.x, cell.y, " ", 1, style);
        let pad = u16::from(cell.width > 1);
        let text = Rect { x: cell.x + pad, width: cell.width - pad, ..cell };
        let cx = e.input.render(text, buf, style, true, false, None);
        app.layout.grid_prompt_cursor = Some((cx, cell.y));
    }
    if grid_was(app.tab()) != before {
        app.drop_cell_hover();
    }
    // The cell under the pointer, or the one of the inspector's entry under it (in the row it
    // shows, the grid's or the peek's): on the hover background, in a selected range too, never
    // selected.
    let t = app.tab();
    let outer = match &t.results {
        Results::Rows(rs) => Some((&**rs, &t.grid)),
        _ => None,
    };
    let hovered = match app.pointer_hover() {
        Some(PointerOn::Cell(r, c)) => outer.map(|g| (g, r, c)),
        Some(PointerOn::PeekCell(r, c)) => app.peek_rows().map(|g| (g, r, c)),
        Some(PointerOn::Detail(c)) => app.peek_rows().or(outer).map(|g| (g, g.1.row, c)),
        _ => None,
    };
    if let Some(((rs, g), r, c)) = hovered.filter(|((_, g), r, c)| (*r, *c) != (g.row, g.col))
        && let Some(cell) = g.cell_rect(r, c, rs.rows.len())
    {
        buf.set_style(cell.intersection(area), crate::widgets::hover_style());
    }
    // Cells a copy just took, from the grid or from the peek, flash over everything else, the
    // cursor's cell included, fading back to how each is drawn now (selection, cursor, hover,
    // stripes).
    if let Some(f) = app.copy_flash_shown() {
        let peek = t.peek.as_deref().and_then(|p| Some((p.rows()?, &p.grid)));
        if let Some((rs, g)) = [outer, peek].into_iter().flatten().find(|(rs, _)| rs.id == f.result) {
            let now = app.now();
            let level = app.copy_flash_fades().then(|| f.level(now));
            let on = now < f.since + crate::app::yank_flash::YANK_FLASH;
            let shown = g.top.max(f.rows.start)..(g.top + g.page_rows).min(f.rows.end);
            for r in shown {
                for &(_, _, c) in g.hit_cols.iter().filter(|h| f.covers(r, h.2)) {
                    if let Some(cell) = g.cell_rect(r, c, rs.rows.len()) {
                        crate::app::yank_flash::paint(buf, cell.intersection(area), th.yank_flash, level, on);
                    }
                }
            }
        }
    }
    // Rows of the spill file that could not be read are shown as not read, and said so.
    if let Some(fault) = app.tabs.active_mut().grid.read_error.take() {
        app.results_read_failed(&fault);
    }
}

#[cfg(test)]
mod tests;

/// The peek below the grid's row, full width over the lines the grid left it (#895): a title
/// rule (its table and filter, how many rows), its rows as a grid of their own (or what it says
/// in their place), a bottom rule with its keys.
fn draw_peek(app: &mut App, area: Rect, buf: &mut Buffer) {
    use crate::app::follow_key::Way;
    use crate::app::peek::PeekState;
    use crate::app::relations::RelationsAction as RA;
    let th = theme::cur();
    let t = app.tab();
    let Some(g) = t.grid.gap.filter(|g| g.height >= 3) else { return };
    let Some(p) = t.peek.as_deref() else { return };
    let rect = Rect { y: g.y, height: g.height, ..area };
    let w = rect.width as usize;
    // The grid's data lines as it laid them out (its rows and the peek's): the area it was
    // drawn in may be shorter than the results (a note or the search's line below it).
    let lines = t.grid.page_rows + g.height as usize;
    let key = |a: RA| app.key_for(crate::app::action::Action::Relations(a), Ctx::GridPeek);
    let (close, again) = (key(RA::PeekClose), key(RA::PeekRead));
    let open = key(match p.open.way {
        Way::Referenced => RA::Referenced,
        Way::Referencing => RA::Referencing,
    });
    let hints = match &p.state {
        PeekState::Reading => Msg::PeekHintsReading { close },
        PeekState::Failed(_) => Msg::PeekHintsFailed { again, close },
        PeekState::Rows(_) => Msg::PeekHints { close, open, again },
    };
    let hints = app.i18n.msg(&hints).to_string();
    let count = p.count(lines).map(|m| app.i18n.msg(&m).to_string()).unwrap_or_default();
    let mut title = format!("{} · {}", p.open.table.label(), p.open.filter);
    // Read beside a result the tab's session holds.
    if p.own_read || p.own.is_some() {
        title = format!("{title} · {}", app.i18n.label(Label::PeekOwnSession));
    }
    let text = p.text(&app.i18n);
    let failed = matches!(p.state, PeekState::Failed(_));
    let band = Style::new().bg(th.surface);
    let rule_style = band.fg(th.border);
    let words_style = band.fg(th.fg_muted);
    // `── left ───── right ─`, cut to the width (the right part kept).
    let rule = |buf: &mut Buffer, y: u16, left: &str, right: &str| {
        buf.set_style(Rect { y, height: 1, ..rect }, rule_style);
        let right = if right.is_empty() { String::new() } else { format!(" {right} ─") };
        let room = w.saturating_sub(width(&right) + 4);
        let left = clip(left, room);
        let head = format!("── {left} ");
        let fill = w.saturating_sub(width(&head) + width(&right));
        buf.set_stringn(rect.x, y, "──", w, rule_style);
        buf.set_stringn(rect.x + 3, y, &left, w.saturating_sub(3), words_style);
        let x = rect.x + width(&head) as u16;
        buf.set_stringn(x, y, "─".repeat(fill), fill, rule_style);
        let rx = x + fill as u16;
        buf.set_stringn(rx, y, &right, w.saturating_sub(width(&head) + fill), words_style);
        // Its last `─`, where the peek is wide enough for it.
        if !right.is_empty() && usize::from(rx) + width(&right) <= usize::from(rect.right()) {
            buf.set_stringn(rx + width(&right) as u16 - 1, y, "─", 1, rule_style);
        }
    };
    rule(buf, rect.y, &title, &count);
    rule(buf, rect.y + rect.height - 1, &hints, "");
    let body = Rect { y: rect.y + 1, height: rect.height - 2, ..rect };
    match text {
        Some(text) => {
            buf.set_style(body, band);
            let color = if failed { th.warning } else { th.fg_dim };
            let lines = wrap_words(&text, w.saturating_sub(2).max(1));
            for (i, line) in lines.iter().take(body.height as usize).enumerate() {
                buf.set_stringn(body.x + 1, body.y + i as u16, line, w.saturating_sub(1), band.fg(color));
            }
        }
        None => {
            let focused = app.focus == Focus::Results;
            let icons = app.icons_on();
            let keys = app.tab_keys(app.tab());
            let marks: Vec<datarig_core::driver::KeyMarks> = match &p.state {
                PeekState::Rows(rs) => rs.columns.iter().map(|c| keys.marks(c.meta.origin.as_ref())).collect(),
                _ => Vec::new(),
            };
            let look = crate::widgets::grid::Look { marks: &marks, icons, ..Default::default() };
            let i18n = &app.i18n;
            let t = app.tabs.active_mut();
            if let Some(p) = t.peek.as_deref_mut()
                && let PeekState::Rows(rs) = &mut p.state
            {
                crate::widgets::grid::render(rs, &mut p.grid, body, buf, i18n, focused, look);
            }
        }
    }
    if let Some(p) = app.tabs.active_mut().peek.as_deref_mut() {
        p.area = rect;
    }
}
