//! Drawing the explorer: "＋ New connection" pinned on top, under it the rows the top of a scrolled
//! list is in (see [`crate::app::explorer::view`]), then sections whose heads look
//! alike (an icon with icons on, the name, how many): "Connections" with the folders and each
//! profile with its state (`○` not connected, a spinner while connecting,
//! `●` connected, `✕` failed) in the profile's color, its icon and name (the name in its
//! environment's color, bold while connected and muted while not; after it the lock, `RO` with
//! icons off, in the read-only mark's blue, when its rules are read-only), the error line under a
//! failed profile (an environment mark in the error color when the environment it names is not
//! defined), and under a connected one its server's databases (its own first, marked
//! `default`), each with its schema tree. With icons on every node of the tree has
//! an icon of its kind, and a column that is no key the icon of its type. A table or a
//! materialized view has the estimates of its rows and size after its name, dim and on the
//! right, as many of them as there is room for (the name first); those of the largest objects
//! of their schema are amber, or red from 1 GiB (`[explorer] size_heat = "3"`; with `"5"`
//! yellow, amber from 100 MiB, orange from 1 GiB and red from 10 GiB; see
//! [`crate::widgets::tree::size_heat`]). An open table shows
//! its structure (see `widgets::tree`): each group with its icon, each item with its group's.
//! The "Tunnels" section lists the tunnel presets: each with its icon in the color of its shared
//! connection's state (muted closed, a spinner while it opens, the success color open, the error
//! color lost; `○`, `●`, `✕` with icons off), its bastion and how many profiles name it, and
//! under it, opened, the profiles connected through it now. The "Environments" section lists the
//! environments the same way: each with its chip in its color (`●` with icons off), its badge,
//! its rules in a few words and how many profiles name it; without one, a row that adds the
//! presets. The "Session presets" section lists the session presets: each with its icon (`◇` with
//! icons off), its database, how many statements (in the warning color when one changes a
//! setting the server's checks depend on) and profiles it has, under it the first statement that
//! is not allowed, in the error color, and, opened, the profiles that use it. Circles stand for a
//! profile's connection alone (and for the marks with icons off).

use crate::app::action::{Action, ExplorerAction};
use crate::app::environments::rules_parts;
use crate::app::explorer::view::{self, Line, View};
use crate::app::explorer::{Row, RowKind};
use crate::app::hover::PointerOn;
use crate::app::relations::{Referrer, referenced_by};
use crate::app::{App, Keys, NodeState};
use crate::icons::{self, KeyMark, TreeIcon, TypeCategory};
use crate::keymap::Ctx;
use crate::text::{Align, clip, cut_middle, fit, human_bytes, human_count, width, wrap_words};
use crate::theme::{self, Theme};
use crate::widgets::tree::{Group, Heat, Node, ObjectView, Structure, Tree};
use crate::widgets::{put, spinner_at};
use datarig_core::driver::ddl::RoutineKind;
use datarig_core::driver::structure::{
    ColumnFill, FkAction, ItemColumn, RelationStats, StructureColumn, StructureGroup, TableStructure, TriggerEvent,
};
use datarig_core::driver::{KeyMarks, Routine, Signature};
use datarig_core::sql::complete::Catalog;
use datarig_i18n::{Label, Msg};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

/// State marks of a profile node.
pub const DISCONNECTED: &str = "○";
pub const CONNECTED: &str = "●";
pub const FAILED: &str = "✕";

/// One drawn row: `(text, style)` parts after the indentation and the arrow.
fn row_parts(app: &App, row: &Row) -> Vec<(String, Style)> {
    let th = theme::cur();
    let fg = |c: Color| Style::new().fg(c);
    match &row.kind {
        RowKind::NewConnection => {
            vec![(format!("＋ {}", app.i18n.label(Label::ExplorerNewConnection)), fg(th.accent))]
        }
        RowKind::ConnectionsHeader => {
            header_parts(app, icons::CONNECTIONS, Label::ExplorerConnections, app.profiles.len())
        }
        RowKind::Folder(f) => vec![(f.name().to_string(), fg(th.fg_muted).add_modifier(Modifier::BOLD))],
        RowKind::Profile(id) => {
            let Some(p) = app.profile(*id) else { return Vec::new() };
            let color = theme::profile_color(p.display_color());
            let state = app.conns.state(*id);
            let mark = match state {
                NodeState::Disconnected => (DISCONNECTED.to_string(), fg(color)),
                NodeState::Connecting => {
                    let started = app.conns.get(*id).and_then(|c| c.connecting.as_ref()).map(|c| c.started);
                    (started.map_or("⠋", |t| spinner_at(t, app.now())).to_string(), fg(th.accent))
                }
                NodeState::Connected => (CONNECTED.to_string(), fg(color)),
                NodeState::Failed => (FAILED.to_string(), fg(th.error)),
            };
            let mut parts = vec![
                mark,
                (" ".into(), fg(th.fg)),
                (icons::cell(p, app.icons_on()), fg(color)),
                (p.name.clone(), app.profile_name_style(*id)),
            ];
            // A tab of it has an open transaction (the tab bar's mark, the same with icons off):
            // in the error color once it stayed idle past its environment's warning.
            let tabs = || app.tabs.iter().filter(|t| t.profile == Some(*id) && t.exec.user_tx());
            if tabs().next().is_some() {
                let idle = tabs().any(App::tx_idle_warned);
                let color = if idle { th.error } else { th.warning };
                parts.push((format!(" {}", crate::widgets::tabbar::TX_OPEN), fg(color)));
            }
            // Through an SSH tunnel: a small mark (in the error color when its tunnel setting is
            // wrong: a preset that is not there, or two tunnels).
            match app.route_of(p) {
                Ok(datarig_core::profile::tunnel::Route::Direct) => {}
                Ok(_) => parts.push((format!(" {}", icons::tunnel(app.icons_on())), fg(th.fg_muted))),
                Err(_) => parts.push((format!(" {}", icons::tunnel(app.icons_on())), fg(th.error))),
            }
            // An environment that is not defined: its mark in the error color (it does not
            // connect); else read-only (the effective rules): the lock, or `RO` with icons off,
            // in the read-only mark's color.
            if app.policy_of(*id).is_err() {
                parts.push((format!(" {}", icons::environment(app.icons_on())), fg(th.error)));
            } else if app.read_only(*id) {
                let ro = match app.icons_on() {
                    true => icons::READ_ONLY.to_string(),
                    false => app.i18n.label(Label::ExplorerReadOnly).to_string(),
                };
                parts.push((
                    format!(" {ro}"),
                    fg(crate::app::environments::read_only_color(&th)).add_modifier(Modifier::BOLD),
                ));
            }
            parts
        }
        RowKind::ProfileError(id) => {
            let c = app.conns.get(*id);
            // Closed for being idle (or by the server for that) is no failure.
            let why = c.and_then(|c| c.error.as_ref().or(c.idle_closed.as_ref()));
            let style = match why.map(|n| n.level) {
                Some(crate::app::Level::Info) => fg(th.fg_dim).add_modifier(Modifier::ITALIC),
                _ => fg(th.error),
            };
            vec![(why.map(|e| e.render(&app.i18n).to_string()).unwrap_or_default(), style)]
        }
        RowKind::Node(id, n) => match (app.conns.get(*id), n) {
            (Some(c), Node::Column(i, g, j, k)) => column_parts(app, (&c.tree, &c.catalog, &c.keys), (*i, *g, *j), *k),
            (Some(c), Node::NoColumns(..)) => {
                let text = match &c.catalog_error {
                    Some(e) => app.i18n.msg(&Msg::TreeColumnsUnreadable { error: e.clone() }),
                    None => app.i18n.label(Label::TreeLoading),
                };
                vec![(text.to_string(), fg(th.fg_dim).add_modifier(Modifier::ITALIC))]
            }
            (Some(c), n) if is_structure(*n) => structure_parts(app, (&c.tree, &c.keys), *n),
            (Some(c), _) => node_parts(app, &c.tree, object_terms(app, *id), *n),
            (None, _) => Vec::new(),
        },
        // The server's databases, the profile's own first and marked.
        RowKind::Database(id, db) => {
            let name = db.clone().unwrap_or_else(|| app.own_database(*id));
            let icon = if app.icons_on() { format!("{} ", icons::DATABASE) } else { String::new() };
            let mut parts = vec![(icon, fg(th.accent)), (name, fg(th.fg))];
            if db.is_none() {
                parts.push((format!(" {}", app.i18n.label(Label::ExplorerDatabaseDefault)), fg(th.fg_dim)));
            }
            parts
        }
        RowKind::DatabasesNote(id) => match app.conns.get(*id).and_then(|c| c.databases.as_ref()) {
            Some(Err(e)) => {
                vec![(app.i18n.msg(&Msg::ExplorerDatabasesUnreadable { error: e.clone() }).to_string(), fg(th.error))]
            }
            _ => {
                vec![(app.i18n.label(Label::TreeLoading).to_string(), fg(th.fg_dim).add_modifier(Modifier::ITALIC))]
            }
        },
        RowKind::DatabaseNote(id, db) => {
            let error = match app.conns.aux(*id, db).and_then(|a| a.schemas.clone()) {
                Some(Err(e)) => e,
                _ => String::new(),
            };
            vec![(app.i18n.msg(&Msg::ExplorerDatabaseUnreadable { error }).to_string(), fg(th.error))]
        }
        RowKind::AuxNode(id, db, n) => match (app.conns.aux(*id, db), n) {
            (Some(a), Node::Column(i, g, j, k)) => column_parts(app, (&a.tree, &a.catalog, &a.keys), (*i, *g, *j), *k),
            (Some(_), Node::NoColumns(..)) | (None, _) => {
                vec![(app.i18n.label(Label::TreeLoading).to_string(), fg(th.fg_dim).add_modifier(Modifier::ITALIC))]
            }
            (Some(a), n) if is_structure(*n) => structure_parts(app, (&a.tree, &a.keys), *n),
            (Some(a), _) => node_parts(app, &a.tree, object_terms(app, *id), *n),
        },
        RowKind::ScriptsHeader => {
            let n = app.script_list.iter().filter(|e| !e.folder).count();
            header_parts(app, icons::SCRIPTS, Label::ExplorerScripts, n)
        }
        RowKind::ScriptFolder(p) => {
            let mut parts = vec![(
                datarig_core::scripts::display_name(p, true).to_string(),
                fg(th.fg_muted).add_modifier(Modifier::BOLD),
            )];
            if app.script_unreadable(p) {
                parts.push((format!(" {}", app.i18n.label(Label::ScriptTreeUnreadable)), fg(th.warning)));
            }
            parts
        }
        RowKind::Script(p) => {
            let icon = if app.icons_on() { format!("{} ", icons::SCRIPT) } else { String::new() };
            let open = app.tabs.find_script(p).is_some();
            let name = if open { fg(th.fg).add_modifier(Modifier::BOLD) } else { fg(th.fg) };
            vec![(icon, fg(th.accent_warm)), (datarig_core::scripts::display_name(p, false).to_string(), name)]
        }
        RowKind::ScriptsEmpty => {
            let key = app.key_for(Action::ScriptSave, Ctx::Nav);
            vec![(app.i18n.msg(&Msg::ExplorerScriptsEmpty { key }).to_string(), fg(th.fg_dim))]
        }
        RowKind::TunnelsHeader => header_parts(app, icons::TUNNELS, Label::ExplorerTunnels, app.presets.len()),
        RowKind::TunnelsEmpty => {
            let key = app.key_for(Action::NewProfile, Ctx::Explorer);
            vec![(app.i18n.msg(&Msg::ExplorerTunnelsEmpty { key }).to_string(), fg(th.fg_dim))]
        }
        RowKind::Tunnel(id) => tunnel_parts(app, *id),
        RowKind::EnvironmentsHeader => {
            header_parts(app, icons::ENVIRONMENT, Label::ExplorerEnvironments, app.environments().len())
        }
        RowKind::EnvironmentPresets => {
            vec![(format!("＋ {}", app.i18n.label(Label::ExplorerEnvironmentPresets)), fg(th.fg_dim))]
        }
        RowKind::Environment(id) => environment_parts(app, *id),
        // The default rules: no color, no badge; their rules and how many profiles use them.
        RowKind::DefaultRules => {
            let mark = if app.icons_on() { icons::ENVIRONMENT_CHIP } else { DISCONNECTED };
            let mut parts = vec![
                (mark.to_string(), fg(th.fg_muted)),
                (" ".into(), fg(th.fg)),
                (app.i18n.label(Label::ExplorerDefaultRules).to_string(), fg(th.fg)),
                ("  ".to_string(), fg(th.fg_dim)),
            ];
            parts.extend(rules_parts(&app.i18n, app.policies.default_rules(), app.icons_on()));
            let users = app.default_rules_users().len() as u64;
            if users > 0 {
                parts.push((format!(" · {}", app.i18n.msg(&Msg::ExplorerTunnelUsers { count: users })), fg(th.fg_dim)));
            }
            parts
        }
        RowKind::DefaultRulesUser(pid) => user_parts(app, *pid),
        RowKind::EnvironmentUser(_, pid) => user_parts(app, *pid),
        RowKind::TunnelError(id) => {
            let text = app.shared.lost.get(id).map(|e| e.render(&app.i18n).to_string());
            vec![(text.unwrap_or_default(), fg(th.error))]
        }
        RowKind::TunnelUser(_, pid) => user_parts(app, *pid),
        RowKind::SessionsHeader => {
            header_parts(app, icons::SESSIONS, Label::ExplorerSessions, app.session_presets().len())
        }
        RowKind::SessionsEmpty => {
            let key = app.key_for(Action::NewProfile, Ctx::Explorer);
            vec![(app.i18n.msg(&Msg::ExplorerSessionsEmpty { key }).to_string(), fg(th.fg_dim))]
        }
        RowKind::Session(id) => session_parts(app, *id),
        RowKind::SessionError(id) => {
            let text = app.session_check(*id).problem.map(|(index, p)| {
                let problem = app.set_problem_text(&p);
                app.i18n.msg(&Msg::ExplorerSessionProblem { index: index.to_string(), problem }).to_string()
            });
            vec![(text.unwrap_or_default(), fg(th.error))]
        }
        RowKind::SessionUser(_, pid) => user_parts(app, *pid),
    }
}

/// A session preset: its icon (`◇` with icons off), its name, its database, how many statements
/// (in the warning color when one changes a setting the server's checks depend on, which a
/// read-only environment refuses) and how many profiles use it.
fn session_parts(app: &App, id: datarig_core::profile::session::SessionPresetId) -> Vec<(String, Style)> {
    let th = theme::cur();
    let fg = |c: Color| Style::new().fg(c);
    let Some(p) = app.session_preset(id) else { return Vec::new() };
    let check = app.session_check(id);
    let mark = if app.icons_on() { icons::SESSION } else { "◇" };
    let color = if check.problem.is_some() { th.error } else { th.fg_muted };
    let mut parts = vec![(mark.to_string(), fg(color)), (" ".into(), fg(th.fg)), (p.name.clone(), fg(th.fg))];
    parts.push((format!("  {}", p.dbms.display()), fg(th.fg_dim)));
    let statements = match p.sql.len() {
        0 => app.i18n.label(Label::ExplorerSessionNone).to_string(),
        n => app.i18n.msg(&Msg::ExplorerSessionStatements { count: n as u64 }).to_string(),
    };
    parts.push((" · ".into(), fg(th.fg_dim)));
    parts.push((statements, fg(if check.risky { th.warning } else { th.fg_dim })));
    let users = app.session_users(&p.name).len() as u64;
    if users > 0 {
        parts.push((format!(" · {}", app.i18n.msg(&Msg::ExplorerTunnelUsers { count: users })), fg(th.fg_dim)));
    }
    parts
}

/// A profile listed under a tunnel preset or an environment: its state and icon in its color,
/// its name as the profile's own row draws it.
fn user_parts(app: &App, pid: datarig_core::profile::ProfileId) -> Vec<(String, Style)> {
    let th = theme::cur();
    let fg = |c: Color| Style::new().fg(c);
    let Some(p) = app.profile(pid) else { return Vec::new() };
    let color = theme::profile_color(p.display_color());
    let mark = match app.conns.state(pid) {
        NodeState::Connected => (CONNECTED.to_string(), fg(color)),
        NodeState::Failed => (FAILED.to_string(), fg(th.error)),
        NodeState::Connecting => {
            let started = app.conns.get(pid).and_then(|c| c.connecting.as_ref()).map(|c| c.started);
            (started.map_or("⠋", |t| spinner_at(t, app.now())).to_string(), fg(th.accent))
        }
        NodeState::Disconnected => (DISCONNECTED.to_string(), fg(color)),
    };
    vec![
        mark,
        (" ".into(), fg(th.fg)),
        (icons::cell(p, app.icons_on()), fg(color)),
        (p.name.clone(), app.profile_name_style(pid)),
    ]
}

/// A section's head: its icon with icons on, its name in the accent, bold, and how many it has,
/// dim.
fn header_parts(app: &App, icon: &str, label: Label, count: usize) -> Vec<(String, Style)> {
    let th = theme::cur();
    let mut parts = Vec::new();
    if app.icons_on() {
        parts.push((format!("{icon} "), Style::new().fg(th.accent)));
    }
    parts.push((app.i18n.label(label).to_string(), Style::new().fg(th.accent).add_modifier(Modifier::BOLD)));
    parts.push((format!(" {count}"), Style::new().fg(th.fg_dim)));
    parts
}

/// An environment: its chip in its color with icons on (muted without a color; with icons off
/// `●`, or `○` without a color), its name, its badge, its rules in a few words and how many
/// profiles name it.
fn environment_parts(app: &App, id: datarig_core::policy::EnvironmentId) -> Vec<(String, Style)> {
    let th = theme::cur();
    let fg = |c: Color| Style::new().fg(c);
    let Some(e) = app.environment(id) else { return Vec::new() };
    let mark = match (e.display_color(), app.icons_on()) {
        (Some(pc), true) => (icons::ENVIRONMENT_CHIP.to_string(), fg(theme::profile_color(pc))),
        (None, true) => (icons::ENVIRONMENT_CHIP.to_string(), fg(th.fg_muted)),
        (Some(pc), false) => (CONNECTED.to_string(), fg(theme::profile_color(pc))),
        (None, false) => (DISCONNECTED.to_string(), fg(th.fg_muted)),
    };
    let mut parts = vec![mark, (" ".into(), fg(th.fg)), (e.name.clone(), fg(th.fg))];
    if let Some(chip) = App::badge_chip(e) {
        parts.push((" ".into(), fg(th.fg)));
        parts.push(chip);
    }
    parts.push(("  ".to_string(), fg(th.fg_dim)));
    parts.extend(rules_parts(&app.i18n, &e.policy, app.icons_on()));
    let users = app.environment_users(&e.name).len() as u64;
    if users > 0 {
        parts.push((format!(" · {}", app.i18n.msg(&Msg::ExplorerTunnelUsers { count: users })), fg(th.fg_dim)));
    }
    parts
}

/// A tunnel preset: its icon in the color of its shared connection's state (the success color
/// open, muted closed, the error color lost; the spinner while it opens; with icons off `●`,
/// `○` and `✕` in those colors), its name, its bastion, and how many profiles name it.
fn tunnel_parts(app: &App, id: datarig_core::profile::tunnel::TunnelId) -> Vec<(String, Style)> {
    use crate::app::tunnel::PresetState;
    let th = theme::cur();
    let fg = |c: Color| Style::new().fg(c);
    let Some(p) = app.preset(id) else { return Vec::new() };
    let state = app.preset_state(id);
    let on = app.icons_on();
    let glyph = |off: &str| if on { icons::TUNNEL.to_string() } else { off.to_string() };
    let mark = match state {
        PresetState::Closed => (glyph(DISCONNECTED), fg(th.fg_muted)),
        PresetState::Opening => {
            let started = app.conns.attempt().map(|c| c.started);
            (started.map_or("⠋", |t| spinner_at(t, app.now())).to_string(), fg(th.accent))
        }
        PresetState::Open(_) => (glyph(CONNECTED), fg(th.success)),
        PresetState::Dead => (glyph(FAILED), fg(th.error)),
    };
    let mut name = fg(th.fg);
    if matches!(state, PresetState::Open(_)) {
        name = name.add_modifier(Modifier::BOLD);
    }
    let mut parts = vec![mark, (" ".into(), fg(th.fg)), (p.name.clone(), name)];
    parts.push((format!("  {}", App::bastion_text(&p.settings)), fg(th.fg_dim)));
    let users = app.preset_users(&p.name).len() as u64;
    let detail = match state {
        PresetState::Open(n) => Some(Msg::ExplorerTunnelOpen { count: n as u64 }),
        _ if users > 0 => Some(Msg::ExplorerTunnelUsers { count: users }),
        _ => None,
    };
    if let Some(m) = detail {
        parts.push((format!(" · {}", app.i18n.msg(&m)), fg(th.fg_dim)));
    }
    parts
}

/// What the explorer calls the primary relation group for profile `id` (`Tables` vs `Collections`).
fn object_terms(app: &App, id: datarig_core::profile::ProfileId) -> datarig_core::engine::ObjectTerms {
    app.profile_language(Some(id)).engine().spec().catalogue.object_terms()
}

/// A node of a schema tree: its icon with icons on, then its label.
fn node_parts(app: &App, tree: &Tree, terms: datarig_core::engine::ObjectTerms, n: Node) -> Vec<(String, Style)> {
    let th = theme::cur();
    let icon = match n {
        _ if !app.icons_on() => None,
        Node::Schema(_) => Some(TreeIcon::Schema),
        Node::Group(_, Group::Tables) => Some(TreeIcon::Tables),
        Node::Group(_, Group::Views) => Some(TreeIcon::Views),
        Node::Object(_, Group::Tables, _) => Some(TreeIcon::Table),
        Node::Object(i, Group::Views, j) if tree.is_materialized(i, j) => Some(TreeIcon::MaterializedView),
        Node::Object(_, Group::Views, _) => Some(TreeIcon::View),
        Node::Routines(_, RoutineKind::Procedure) | Node::Routine(_, RoutineKind::Procedure, _) => {
            Some(TreeIcon::Procedure)
        }
        Node::Routines(_, RoutineKind::Function) | Node::Routine(_, RoutineKind::Function, _) => {
            Some(TreeIcon::Function)
        }
        _ => None,
    };
    // A routine's argument types after its name (empty where its engine has no overloads).
    if let Some((name, types)) = routine_text(tree, n, usize::MAX) {
        let icon = icon.map(|i| (format!("{} ", i.glyph()), Style::new().fg(th.accent)));
        let text = [(name, Style::new().fg(th.fg)), (types, Style::new().fg(th.fg_muted))];
        return icon.into_iter().chain(text).collect();
    }
    let label = tree.label(n, &app.i18n, terms);
    match icon {
        // A group's icon is as muted as its name; a schema's and an object's in the accent, as
        // a database's.
        Some(i) => {
            let color = if matches!(n, Node::Group(..) | Node::Routines(..)) { th.fg_muted } else { th.accent };
            vec![(format!("{} ", i.glyph()), Style::new().fg(color)), label]
        }
        None => vec![label],
    }
}

/// A type as a routine's line writes it: PostgreSQL's own shorter name of it, and without its
/// schema where that is the routine's (`schema`). The status bar has the server's words.
fn short_type(t: &str, schema: &str) -> String {
    let t = t.strip_prefix(schema).and_then(|r| r.strip_prefix('.')).unwrap_or(t);
    let (base, array) = t.strip_suffix("[]").map_or((t, ""), |b| (b, "[]"));
    let base = match base {
        "timestamp with time zone" => "timestamptz",
        "timestamp without time zone" => "timestamp",
        "time with time zone" => "timetz",
        "time without time zone" => "time",
        "character varying" => "varchar",
        "double precision" => "float8",
        "integer" => "int",
        "boolean" => "bool",
        b => b,
    };
    format!("{base}{array}")
}

/// Routine `n` in `w` columns: its name, and the types of its arguments where its engine has
/// overloads. Too long, the types of one without an overload go whole (a part of them would read
/// as a part of the name); an overload keeps both, each cut in its middle, the name first.
fn routine_text(tree: &Tree, n: Node, w: usize) -> Option<(String, String)> {
    let Node::Routine(i, k, j) = n else { return None };
    let r = tree.routine(i, k, j)?;
    let Some(s) = &r.signature else { return Some((r.name.clone(), String::new())) };
    let schema = tree.schema_of(n).unwrap_or_default();
    let types: Vec<String> = s.types.iter().map(|t| short_type(t, schema)).collect();
    let types = format!("({})", types.join(", "));
    if width(&r.name) + width(&types) <= w {
        return Some((r.name.clone(), types));
    }
    if !tree.overloaded(i, k, j) {
        return Some((r.name.clone(), String::new()));
    }
    let name = width(&r.name).min(w.saturating_sub(width(&types)).max(w / 2));
    Some((cut_middle(&r.name, name), cut_middle(&types, w.saturating_sub(name))))
}

/// The count ` (85 from extensions)` of group `n` of routines, of extensions alone, in words for a
/// line with room for `room` columns in all: shorter (` (85 ext.)`), then ` (+85)`, where less than
/// four columns of the group's name would be left. `None` for any other node.
fn extensions_count(app: &App, tree: &Tree, n: Node, room: usize) -> Option<String> {
    let Node::Routines(i, k) = n else { return None };
    let count = tree.schemas.get(i)?.routines.of_extensions_alone(k)? as u64;
    let short = format!(" ({})", app.i18n.msg(&Msg::TreeFromExtensionsShort { count }));
    Some(if room >= width(&short) + 4 { short } else { format!(" (+{count})") })
}

/// A routine whole, for the status bar: `area(w integer, h integer) → integer`.
fn routine_full(r: &Routine) -> String {
    match &r.signature {
        Some(Signature { arguments, result: Some(result), .. }) => format!("{}({arguments}) → {result}", r.name),
        Some(Signature { arguments, .. }) => format!("{}({arguments})", r.name),
        None => r.name.clone(),
    }
}

/// A node of an open object's structure.
fn is_structure(n: Node) -> bool {
    matches!(
        n,
        Node::StructGroup(..)
            | Node::StructItem(..)
            | Node::StructDetail(..)
            | Node::StructColumns(..)
            | Node::StructColumn(..)
            | Node::StructNote(..)
    )
}

fn group_label(g: StructureGroup) -> Label {
    match g {
        StructureGroup::Columns => Label::TreeGroupColumns,
        StructureGroup::PrimaryKey => Label::TreeGroupPrimaryKey,
        StructureGroup::ForeignKeys => Label::TreeGroupForeignKeys,
        StructureGroup::ReferencedBy => Label::TreeGroupReferencedBy,
        StructureGroup::Indexes => Label::TreeGroupIndexes,
        StructureGroup::UniqueConstraints => Label::TreeGroupUniqueConstraints,
        StructureGroup::CheckConstraints => Label::TreeGroupCheckConstraints,
        StructureGroup::Triggers => Label::TreeGroupTriggers,
    }
}

/// The color of a structure group's icon: a key's as its column mark, the others as muted as a
/// group's name.
fn group_icon_style(g: StructureGroup) -> Style {
    let th = theme::cur();
    let color = match g {
        StructureGroup::PrimaryKey => th.key_color(KeyMark::Pk),
        StructureGroup::ForeignKeys | StructureGroup::ReferencedBy => th.key_color(KeyMark::Fk),
        StructureGroup::UniqueConstraints => th.key_color(KeyMark::Uq),
        _ => th.fg_muted,
    };
    Style::new().fg(color)
}

/// A node of an open object's structure: a group (`Columns (7)`; an empty one dim, without a
/// count), an item with what it is in dim text, an item's line, an item's `Columns (2)` and
/// each of them, or why the structure is not there. Referenced By is read from `keys`.
fn structure_parts(app: &App, (tree, keys): (&Tree, &Keys), n: Node) -> Vec<(String, Style)> {
    let th = theme::cur();
    let dim = Style::new().fg(th.fg_dim);
    let (Node::StructGroup(i, g, j, _)
    | Node::StructItem(i, g, j, _, _)
    | Node::StructDetail(i, g, j, _, _, _)
    | Node::StructColumns(i, g, j, _, _)
    | Node::StructColumn(i, g, j, _, _, _)
    | Node::StructNote(i, g, j)) = n
    else {
        return Vec::new();
    };
    let view = tree.object_view(i, g, j);
    let Some(st) = view.and_then(ObjectView::loaded) else {
        return match view.map(|v| &v.structure) {
            Some(Structure::Failed(error)) => {
                let text = app.i18n.msg(&Msg::TreeStructureUnreadable { error: error.clone() });
                vec![(text.to_string(), Style::new().fg(th.error))]
            }
            _ => vec![(app.i18n.label(Label::TreeLoading).to_string(), dim.add_modifier(Modifier::ITALIC))],
        };
    };
    let on = app.icons_on();
    match n {
        Node::StructGroup(.., StructureGroup::ReferencedBy) | Node::StructItem(.., StructureGroup::ReferencedBy, _) => {
            let (schema, name) = tree.object_name(i, g, j).unwrap_or_default();
            referrer_parts(app, &referenced_by(keys, &schema, &name), &schema, n)
        }
        Node::StructGroup(.., sg) => {
            let count = st.count(sg);
            let mut parts = Vec::new();
            if on {
                let style = if count == 0 { dim } else { group_icon_style(sg) };
                parts.push((format!("{} ", icons::structure(sg)), style));
            }
            let label = app.i18n.label(group_label(sg)).to_string();
            if st.hidden.contains(&sg) {
                parts.push((label, dim));
                // Columns listed are the table's; others may not be.
                let unknown = match sg {
                    StructureGroup::Columns => Label::TreeGroupHiddenColumns,
                    _ => Label::TreeGroupHidden,
                };
                let unknown = app.i18n.label(unknown);
                parts.push((format!(" · {unknown}"), Style::new().fg(th.warning)));
            } else if count == 0 {
                parts.push((label, dim));
            } else {
                parts.push((label, Style::new().fg(th.fg_muted)));
                // A table has one primary key at most: no count.
                if sg != StructureGroup::PrimaryKey {
                    parts.push((format!(" ({count})"), dim));
                }
            }
            // Read in the form of a version the server's could not be told to be: what that
            // form does not list may be missing.
            if st.version_unsure.contains(&sg) && !st.hidden.contains(&sg) {
                let why = match sg {
                    StructureGroup::Columns => Label::TreeGroupVersionUnsureColumns,
                    _ => Label::TreeGroupVersionUnsure,
                };
                parts.push((format!(" \u{b7} {}", app.i18n.label(why)), Style::new().fg(th.warning)));
            }
            parts
        }
        Node::StructItem(.., sg, k) => item_parts(app, st, sg, k),
        // As the table's Columns group, with its icon.
        Node::StructColumns(.., sg, k) => {
            let count = st.item_columns(sg, k).len();
            let mut parts = Vec::new();
            if on {
                parts.push((format!("{} ", icons::structure(StructureGroup::Columns)), Style::new().fg(th.fg_muted)));
            }
            parts.push((app.i18n.label(Label::TreeGroupColumns).to_string(), Style::new().fg(th.fg_muted)));
            parts.push((format!(" ({count})"), dim));
            parts
        }
        Node::StructColumn(.., sg, k, m) => {
            let Some(c) = st.item_columns(sg, k).into_iter().nth(m) else { return Vec::new() };
            let schema = tree.object_name(i, g, j).map(|(s, _)| s).unwrap_or_default();
            item_column_parts(st, sg, k, &c, &schema, on)
        }
        Node::StructDetail(.., StructureGroup::ForeignKeys, k, _) => {
            let Some(f) = st.foreign_keys.get(k) else { return Vec::new() };
            let mut text =
                format!("{} → {}.{}({})", f.columns.join(", "), f.ref_schema, f.ref_table, f.ref_columns.join(", "));
            // `NO ACTION`, the default, is left out.
            for (what, action) in [("ON DELETE", f.on_delete), ("ON UPDATE", f.on_update)] {
                if action != FkAction::NoAction {
                    text.push_str(&format!(" · {what} {}", action.sql()));
                }
            }
            vec![(text, Style::new().fg(th.fg_muted))]
        }
        Node::StructDetail(.., StructureGroup::Triggers, k, _) => {
            let Some(c) = st.triggers.get(k).and_then(|t| t.condition.as_ref()) else { return Vec::new() };
            vec![(format!("WHEN ({c})"), Style::new().fg(th.fg_muted))]
        }
        _ => Vec::new(),
    }
}

/// Item `k` of group `sg`: a column with its key marks (or its type's icon) and `type, not
/// null, default …`; anything else with its group's icon, its name and what it is.
fn item_parts(app: &App, st: &TableStructure, sg: StructureGroup, k: usize) -> Vec<(String, Style)> {
    let th = theme::cur();
    let on = app.icons_on();
    let dim = Style::new().fg(th.fg_dim);
    let name = |n: &str| (n.to_string(), Style::new().fg(th.fg));
    let icon = if on { vec![(format!("{} ", icons::structure(sg)), group_icon_style(sg))] } else { Vec::new() };
    let mut parts = match sg {
        StructureGroup::Columns => {
            let Some(c) = st.columns.get(k) else { return Vec::new() };
            let mut parts = mark_parts(st.marks(&c.name), &c.type_name, on);
            parts.push(name(&c.name));
            parts.push((format!("  {}", column_detail(c)), dim));
            return parts;
        }
        StructureGroup::PrimaryKey => {
            let Some(p) = &st.primary_key else { return Vec::new() };
            vec![name(&p.name)]
        }
        StructureGroup::ForeignKeys => {
            let Some(f) = st.foreign_keys.get(k) else { return Vec::new() };
            vec![name(&f.name), (format!("  → {}.{}", f.ref_schema, f.ref_table), dim)]
        }
        // Drawn from the keys ([`referrer_parts`]).
        StructureGroup::ReferencedBy => return Vec::new(),
        StructureGroup::Indexes => {
            let Some(x) = st.indexes.get(k) else { return Vec::new() };
            let mut detail = format!("({})", x.keys().join(", "));
            if !x.include.is_empty() {
                detail.push_str(&format!(" INCLUDE ({})", x.include.join(", ")));
            }
            if x.unique {
                detail.push_str(" UNIQUE");
            }
            detail.push_str(&format!(" {}", x.method));
            if let Some(p) = &x.predicate {
                detail.push_str(&format!(" WHERE {p}"));
            }
            let backs = if x.primary {
                Some(Label::TreeIndexPrimary)
            } else if x.constraint {
                Some(Label::TreeIndexConstraint)
            } else {
                None
            };
            if let Some(l) = backs {
                detail.push_str(&format!(" · {}", app.i18n.label(l)));
            }
            vec![name(&x.name), (format!("  {detail}"), dim)]
        }
        StructureGroup::UniqueConstraints => {
            let Some(u) = st.unique_constraints.get(k) else { return Vec::new() };
            vec![name(&u.name), (format!("  ({})", u.columns.join(", ")), dim)]
        }
        StructureGroup::CheckConstraints => {
            let Some(c) = st.checks.get(k) else { return Vec::new() };
            let mut parts = vec![name(&c.name), (format!("  {}", c.expression), dim)];
            if !c.enforced() {
                let off = app.i18n.label(Label::TreeCheckNotEnforced);
                parts.push((format!(" · {off}"), Style::new().fg(th.warning)));
            }
            parts
        }
        StructureGroup::Triggers => {
            let Some(t) = st.triggers.get(k) else { return Vec::new() };
            let events: Vec<String> = t
                .events
                .iter()
                .map(|e| match e {
                    TriggerEvent::Update if !t.update_columns.is_empty() => {
                        format!("UPDATE OF {}", t.update_columns.join(", "))
                    }
                    e => e.sql().to_string(),
                })
                .collect();
            let each = if t.for_each_row { "FOR EACH ROW" } else { "FOR EACH STATEMENT" };
            // Its `WHEN` condition has a line of its own, under it. A trigger that calls no
            // function (MySQL's run statements of their own) names none.
            let mut detail = format!("  {} {} · {each}", t.timing.sql(), events.join(" OR "));
            if !t.function.is_empty() {
                detail.push_str(&format!(" · {}()", t.function));
            }
            let mut parts = vec![name(&t.name), (detail, dim)];
            if !t.enabled {
                let off = app.i18n.label(Label::TreeTriggerDisabled);
                parts.push((format!(" · {off}"), Style::new().fg(th.warning)));
            }
            parts
        }
    };
    let mut out = icon;
    out.append(&mut parts);
    out
}

/// The Referenced By group of a table of schema `schema` (`lines`, [`referenced_by`]) or its
/// line: the group with how many tables reference it (`…` while the keys are not read, none
/// when the links are not known); a line as `order_items.order_id` (`(a, b)` for several
/// columns, the schema named when it is another than the table's) with its constraint's name,
/// dim, or what is not known.
fn referrer_parts(app: &App, lines: &[Referrer], schema: &str, n: Node) -> Vec<(String, Style)> {
    let th = theme::cur();
    let dim = Style::new().fg(th.fg_dim);
    let on = app.icons_on();
    let icon = |style| (format!("{} ", icons::structure(StructureGroup::ReferencedBy)), style);
    let links = lines.iter().filter(|l| matches!(l, Referrer::Link { .. })).count();
    match n {
        Node::StructGroup(..) => {
            let mut parts = Vec::new();
            if on {
                parts.push(icon(if lines.is_empty() { dim } else { group_icon_style(StructureGroup::ReferencedBy) }));
            }
            let label = app.i18n.label(Label::TreeGroupReferencedBy).to_string();
            if lines.is_empty() {
                parts.push((label, dim));
                return parts;
            }
            parts.push((label, Style::new().fg(th.fg_muted)));
            if lines == [Referrer::NotRead] {
                parts.push((" (…)".to_string(), dim));
            } else if links > 0 {
                parts.push((format!(" ({links})"), dim));
            }
            parts
        }
        Node::StructItem(.., k) => {
            let Some(line) = lines.get(k) else { return Vec::new() };
            let mut parts = if on { vec![icon(group_icon_style(StructureGroup::ReferencedBy))] } else { Vec::new() };
            let note = match line {
                Referrer::Link { table, columns, name } => {
                    let from = if table.schema == schema { table.name.clone() } else { table.label() };
                    let columns =
                        if columns.len() == 1 { columns.join("") } else { format!("({})", columns.join(", ")) };
                    parts.push((format!("{from}.{columns}"), Style::new().fg(th.fg)));
                    if let Some(name) = name {
                        parts.push((format!("  {name}"), dim));
                    }
                    return parts;
                }
                Referrer::NotRead => Label::TreeReferencedByNotRead,
                Referrer::Failed => Label::TreeReferencedByFailed,
                Referrer::NoLinks => Label::TreeReferencedByNoLinks,
                Referrer::Unseen => Label::TreeReferencedByUnseen,
            };
            let style = match line {
                Referrer::Unseen => Style::new().fg(th.warning),
                _ => dim.add_modifier(Modifier::ITALIC),
            };
            parts.push((app.i18n.label(note).to_string(), style));
            parts
        }
        _ => Vec::new(),
    }
}

/// What a column is, as its line says after its name: `bigint, not null, default …`, and
/// `invisible` when `SELECT *` leaves it out.
fn column_detail(c: &StructureColumn) -> String {
    let mut detail = vec![c.type_name.clone()];
    if c.not_null {
        detail.push("not null".into());
    }
    if let Some(d) = &c.default {
        detail.push(format!("default {d}"));
    }
    match &c.fill {
        ColumnFill::Default => {}
        ColumnFill::Stored(e) => detail.push(format!("generated ({e})")),
        ColumnFill::Virtual(e) => detail.push(format!("generated ({e}) virtual")),
        ColumnFill::IdentityAlways => detail.push("identity always".into()),
        ColumnFill::IdentityByDefault => detail.push("identity".into()),
        ColumnFill::AutoIncrement => detail.push("auto_increment".into()),
        // Its type (`timestamp`) or its period says it.
        ColumnFill::ServerSet => {}
    }
    // Left out of `SELECT *` (MySQL and MariaDB `INVISIBLE`).
    if c.invisible {
        detail.push("invisible".into());
    }
    detail.join(", ")
}

/// Column `c` of item `k` of group `sg` (in schema `schema`): as the table's Columns group
/// shows it (its key marks or its type's icon, its name, what it is), a foreign key's with the
/// column it references (its schema left out when it is the table's), an index key's with its
/// options, an `INCLUDE` column marked; an expression's key as its text, marked.
fn item_column_parts(
    st: &TableStructure,
    sg: StructureGroup,
    k: usize,
    c: &ItemColumn,
    schema: &str,
    on: bool,
) -> Vec<(String, Style)> {
    let th = theme::cur();
    let dim = Style::new().fg(th.fg_dim);
    let table_column = c.column.as_deref().and_then(|n| st.column(n));
    let mut parts = match table_column {
        Some(col) => mark_parts(st.marks(&col.name), &col.type_name, on),
        None if on => vec![(format!("{} ", TypeCategory::Other.glyph()), dim)],
        None => Vec::new(),
    };
    parts.push((c.text.clone(), Style::new().fg(th.fg)));
    if let (Some(to), Some(f)) = (&c.references, st.foreign_keys.get(k).filter(|_| sg == StructureGroup::ForeignKeys)) {
        let table =
            if f.ref_schema == schema { f.ref_table.clone() } else { format!("{}.{}", f.ref_schema, f.ref_table) };
        parts.push((format!(" → {table}.{to}"), Style::new().fg(th.fg_muted)));
    }
    let mut detail = match (table_column, &c.column) {
        (Some(col), _) => column_detail(col),
        (None, None) => "expression".to_string(),
        (None, Some(_)) => String::new(),
    };
    for extra in [c.options.as_str(), if c.include { "include" } else { "" }] {
        if !extra.is_empty() {
            detail.push_str(&format!("{}{extra}", if detail.is_empty() { "" } else { " · " }));
        }
    }
    if !detail.is_empty() {
        parts.push((format!("  {detail}"), dim));
    }
    parts
}

/// A column's key marks (PK/FK/UQ) or, with icons on, the icon of its type's category when it
/// is no key.
fn mark_parts(marks: KeyMarks, type_name: &str, on: bool) -> Vec<(String, Style)> {
    let th = theme::cur();
    let mut parts: Vec<(String, Style)> = icons::key_marks(marks)
        .into_iter()
        .map(|m| (format!("{} ", m.text(on)), Style::new().fg(th.key_color(m))))
        .collect();
    if on && parts.is_empty() {
        parts.push((format!("{} ", TypeCategory::of(type_name).glyph()), Style::new().fg(th.fg_dim)));
    }
    parts
}

/// A column of an open table: its key marks (PK/FK/UQ, from the profile's key cache) or, with
/// icons on, the icon of its type's category when it is no key, its name and its
/// type.
fn column_parts(
    app: &App,
    (tree, catalog, keys): (&Tree, &Catalog, &Keys),
    (i, g, j): (usize, Group, usize),
    k: usize,
) -> Vec<(String, Style)> {
    let th = theme::cur();
    let Some((schema, table)) = tree.object_name(i, g, j) else { return Vec::new() };
    let Some(col) =
        catalog.relations.iter().find(|r| r.schema == schema && r.name == table).and_then(|r| r.columns.get(k))
    else {
        return Vec::new();
    };
    let marks = keys.catalog().map(|keys| keys.marks_by_name(&schema, &table, &col.name)).unwrap_or_default();
    let mut parts = mark_parts(marks, &col.type_name, app.icons_on());
    parts.push((col.name.clone(), Style::new().fg(th.fg)));
    parts.push((format!("  {}", col.type_name), Style::new().fg(th.fg_dim)));
    parts
}

/// The tree `row` is a node of, and the node.
fn row_node<'a>(app: &'a App, row: &Row) -> Option<(&'a Tree, Node)> {
    match &row.kind {
        RowKind::Node(id, n) => Some((&app.conns.get(*id)?.tree, *n)),
        RowKind::AuxNode(id, db, n) => Some((&app.conns.aux(*id, db)?.tree, *n)),
        _ => None,
    }
}

/// The estimates of the object `row` is, when it has storage and they were read.
fn row_stats(app: &App, row: &Row) -> Option<RelationStats> {
    match row_node(app, row)? {
        (tree, Node::Object(i, g, j)) => tree.object_stats(i, g, j),
        _ => None,
    }
}

/// The style of the size tier of the object `row` is in its schema, when the setting draws it:
/// in three levels amber from 1 MiB and red from 1 GiB; in five yellow, amber from 100 MiB,
/// orange from 1 GiB and red from 10 GiB.
fn row_heat(app: &App, row: &Row) -> Option<Style> {
    use datarig_core::config::SizeHeat;
    let heat = match row_node(app, row)? {
        (tree, Node::Object(i, g, j)) => tree.object_heat(i, g, j)?,
        _ => return None,
    };
    let th = theme::cur();
    Some(match (app.prefs.size_heat, heat) {
        (SizeHeat::Off, _) => return None,
        (SizeHeat::Three, Heat::Mib | Heat::Mib100) => th.size_warm,
        (SizeHeat::Three, Heat::Gib | Heat::Gib10) => th.size_hot,
        (SizeHeat::Five, Heat::Mib) => th.size_mild,
        (SizeHeat::Five, Heat::Mib100) => th.size_warm,
        (SizeHeat::Five, Heat::Gib) => th.size_heated,
        (SizeHeat::Five, Heat::Gib10) => th.size_hot,
    })
}

/// The estimates as an object's line shows them, the longest first: the rows and the size,
/// then the rows alone (a short line drops the size first); the size alone when the rows are
/// not known; nothing when neither is (no statistics yet: the status bar says so).
fn inline_stats(app: &App, s: RelationStats) -> Vec<String> {
    let rows = s.rows.map(|r| app.i18n.msg(&Msg::TreeStatsRows { rows: human_count(r) }).to_string());
    match (rows, s.bytes.map(human_bytes)) {
        (Some(r), Some(size)) => vec![format!("{r} · {size}"), r],
        (Some(r), None) => vec![r],
        (None, Some(size)) => vec![format!("~{size}")],
        (None, None) => Vec::new(),
    }
}

/// The estimates in full words, for the status bar: both are estimates from the server's
/// statistics (`VACUUM`, `ANALYZE`).
fn full_stats(app: &App, s: RelationStats) -> String {
    match (s.rows, s.bytes.map(human_bytes)) {
        (Some(r), Some(size)) => app.i18n.msg(&Msg::TreeStats { rows: human_count(r), size }).to_string(),
        (None, Some(size)) => app.i18n.msg(&Msg::TreeStatsRowsUnknown { size }).to_string(),
        (_, None) => app.i18n.label(Label::TreeStatsUnknown).to_string(),
    }
}

/// Blanks at least between an object's name and its estimates.
const STATS_GAP: usize = 2;

/// The whole line of `row` as the explorer draws it, not cut at its width: the indentation, the
/// arrow and the text (an object's estimates two blanks after its name).
pub(crate) fn row_text(app: &App, row: &Row) -> String {
    let arrow = match app.explorer_arrow(row) {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None => "  ",
    };
    let mut text: String = row_parts(app, row).into_iter().map(|(t, _)| t).collect();
    if let Some(stats) = row_stats(app, row).and_then(|s| inline_stats(app, s).into_iter().next()) {
        text.push_str(&format!("{}{stats}", " ".repeat(STATS_GAP)));
    }
    format!("{}{arrow}{text}", "  ".repeat(row.depth))
}

/// What `row` stands for, whatever it shows now (a connection's state, estimates, key marks):
/// for a node of a schema tree the names of its schema and object, which its kind holds only as
/// places in lists that a reload may change; nothing for other rows, whose kind says it all.
pub(crate) fn row_key(app: &App, row: &Row) -> String {
    let Some((tree, n)) = row_node(app, row) else { return String::new() };
    if let Some(object) = tree.routine_ddl(n) {
        return format!("{object:?}");
    }
    let object = match n {
        Node::Object(i, g, j)
        | Node::NoColumns(i, g, j)
        | Node::StructNote(i, g, j)
        | Node::Column(i, g, j, ..)
        | Node::StructGroup(i, g, j, ..)
        | Node::StructItem(i, g, j, ..)
        | Node::StructDetail(i, g, j, ..)
        | Node::StructColumns(i, g, j, ..)
        | Node::StructColumn(i, g, j, ..) => tree.object_name(i, g, j).map(|(_, o)| o),
        _ => None,
    };
    format!("{}\n{}", tree.schema_of(n).unwrap_or_default(), object.unwrap_or_default())
}

/// The text of `row` without its indentation, arrow and estimates, blanks folded (the action
/// menu's heading).
pub(crate) fn row_name(app: &App, row: &Row) -> String {
    let text: String = row_parts(app, row).into_iter().map(|(t, _)| t).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The whole text of the row under the explorer's cursor, for the status bar, when it is a
/// tunnel preset (or why its connection was lost), part of a table's structure (the explorer is
/// narrow, and cuts the details of deep lines) or an object with storage: its name and its
/// estimates in words, also when it has none yet, or the objects another session's schema
/// change holds (why they are not listed). A structure that could not be read shows why
/// alone (the reason and what to do), which the explorer's line wraps in "structure
/// unavailable".
pub(crate) fn line_preview(app: &App) -> Option<String> {
    let row = app.explorer_row()?;
    // A tunnel preset or an environment: its whole line (the explorer is narrow; its bastion and
    // state, or its badge and rules, follow the name), or why its connection was lost.
    if matches!(
        row.kind,
        RowKind::Tunnel(_)
            | RowKind::TunnelError(_)
            | RowKind::Environment(_)
            | RowKind::DefaultRules
            | RowKind::Session(_)
            | RowKind::SessionError(_)
    ) {
        let text: String = row_parts(app, &row).into_iter().map(|(t, _)| t).collect();
        return Some(text.trim().to_string()).filter(|t| !t.is_empty());
    }
    let (tree, n) = row_node(app, &row)?;
    // Objects another session's schema change holds: why they are not listed, and what to do.
    if let Node::Changing(i, g) = n {
        let key = app.key_for(Action::Explorer(ExplorerAction::Refresh), Ctx::Explorer);
        return Some(app.i18n.msg(&Msg::TreeChangingReason { count: tree.changing(i, g) as u64, key }).to_string());
    }
    let terms = datarig_core::engine::ObjectTerms::Tables;
    if let (Node::Object(..), Some(stats)) = (n, row_stats(app, &row)) {
        return Some(format!("{}{}{}", tree.label(n, &app.i18n, terms).0, " ".repeat(STATS_GAP), full_stats(app, stats)));
    }
    match n {
        // Whole, as the narrow explorer cuts them.
        Node::Routine(i, k, j) => return tree.routine(i, k, j).map(routine_full),
        Node::RoutinesError(_) => return Some(tree.label(n, &app.i18n, terms).0),
        Node::Routines(i, k) if tree.schemas.get(i)?.routines.of_extensions_alone(k).is_none() => {}
        // Which extensions.
        Node::ExtensionRoutines(i, k) | Node::Routines(i, k) => {
            let list = tree.schemas.get(i).map_or(&[][..], |s| s.routines.list(k));
            let names: std::collections::BTreeSet<&str> = list.iter().filter_map(|r| r.extension.as_deref()).collect();
            let names: Vec<&str> = names.into_iter().collect();
            return Some(format!("{}: {}", tree.label(n, &app.i18n, terms).0, names.join(", ")));
        }
        Node::ChangingRoutines(i, k) => {
            let count = tree.schemas.get(i).map_or(0, |s| s.routines.changing(k)) as u64;
            let key = app.key_for(Action::Explorer(ExplorerAction::Refresh), Ctx::Explorer);
            return Some(app.i18n.msg(&Msg::TreeChangingReason { count, key }).to_string());
        }
        _ => {}
    }
    if !is_structure(n) {
        return None;
    }
    if let Node::StructNote(i, g, j) = n
        && let Some(Structure::Failed(error)) = tree.object_view(i, g, j).map(|v| &v.structure)
    {
        return Some(error.clone());
    }
    let text: String = row_parts(app, &row).into_iter().map(|(t, _)| t).collect();
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

/// Background of a row: the cursor's row is highlighted (dimmer without the focus).
fn row_bg(th: &Theme, selected: bool, focused: bool) -> Style {
    match (selected, focused) {
        (true, true) => th.selection,
        (true, false) => th.cursor_line,
        _ => Style::new().bg(th.bg),
    }
}

/// Draw one row on the one-line `line`; `hover`: the pointer is on the cell (x, y), lighting
/// the row's arrow drawn there. Returns whether it did.
fn draw_row(app: &App, row: &Row, line: Rect, bg: Style, hover: Option<(u16, u16)>, buf: &mut Buffer) -> bool {
    let th = theme::cur();
    let (x, y, w) = (line.x, line.y, line.width as usize);
    buf.set_stringn(x, y, fit("", w, Align::Left), w, bg);
    let indent = row.depth * 2;
    let arrow = match app.explorer_arrow(row) {
        Some(true) => "▾ ",
        Some(false) => "▸ ",
        None => "  ",
    };
    let mut cx = indent;
    let lit = arrow != "  " && cx < w && hover == Some((x + cx as u16, y));
    if cx < w {
        let style =
            if lit { Style::new().fg(th.accent).add_modifier(Modifier::BOLD) } else { Style::new().fg(th.fg_muted) };
        put(buf, x + cx as u16, y, arrow, w - cx, style.patch(bg));
    }
    cx += 2;
    let mut parts = row_parts(app, row);
    // A routine's name and types as they fit.
    if let Some((tree, n @ Node::Routine(..))) = row_node(app, row) {
        let icon: usize = if app.icons_on() { width(&parts[0].0) } else { 0 };
        if let Some((name, types)) = routine_text(tree, n, w.saturating_sub(cx + icon))
            && let [.., a, b] = &mut parts[..]
        {
            (a.0, b.0) = (name, types);
        }
    }
    // A routine group too long for the line keeps its count: its name gives way.
    if let Some((tree, n @ (Node::Routines(..) | Node::ExtensionRoutines(..)))) = row_node(app, row) {
        let icon: usize = parts.iter().take(parts.len().saturating_sub(1)).map(|(t, _)| width(t)).sum();
        let room = w.saturating_sub(cx + icon);
        if let Some((text, _)) = parts.last_mut()
            && width(text) > room
            && let Some(at) = text.rfind(" (")
        {
            let count = text.split_off(at);
            let count = extensions_count(app, tree, n, room).unwrap_or(count);
            *text = format!("{}{count}", clip(text, room.saturating_sub(width(&count))));
        }
    }
    // Where the last part drawn starts, and whether it is a separator (` · `).
    let mut last: Option<(usize, bool)> = None;
    for (k, (text, style)) in parts.iter().enumerate() {
        if cx >= w {
            // A separator left at the end, before parts the row has no room for: `…` in its
            // place, as a part cut short ends.
            if let Some((at, true)) = last
                && parts[k..].iter().any(|(t, _)| !t.is_empty())
            {
                let dim = Style::new().fg(th.fg_dim).patch(bg);
                put(buf, x + at as u16, y, &fit(" …", w - at, Align::Left), w - at, dim);
            }
            break;
        }
        // A part with a background of its own (an environment's badge) keeps it: the row's would
        // leave the chip's text on the row's background.
        let style = if style.bg.is_some() { *style } else { style.patch(bg) };
        let used = put(buf, x + cx as u16, y, text, w - cx, style);
        last = Some((cx, text.trim() == "·"));
        cx += used as usize;
    }
    // An object's estimates on the right, in the room its name leaves: never over the name;
    // dim, or in its size tier's color when the size is shown (the first text; the rows alone
    // of a narrow explorer stay dim).
    let room = w.saturating_sub(cx + STATS_GAP);
    let stats = row_stats(app, row).map(|s| inline_stats(app, s)).unwrap_or_default();
    if let Some((i, text)) = stats.into_iter().enumerate().find(|(_, t)| width(t) <= room) {
        let at = w - width(&text);
        let style = row_heat(app, row).filter(|_| i == 0).unwrap_or(Style::new().fg(th.fg_dim));
        put(buf, x + at as u16, y, &text, width(&text), style.patch(bg));
    }
    lit
}

/// The name of `row`, a pinned one, on the path line: its name alone, without icon, marks, counts
/// or details.
fn path_name(app: &App, row: &Row) -> String {
    let label = |l: Label| app.i18n.label(l).to_string();
    match &row.kind {
        RowKind::ConnectionsHeader => label(Label::ExplorerConnections),
        RowKind::Folder(f) => f.name().to_string(),
        RowKind::Profile(id) => app.profile(*id).map(|p| p.name.clone()).unwrap_or_default(),
        RowKind::Database(id, db) => db.clone().unwrap_or_else(|| app.own_database(*id)),
        RowKind::TunnelsHeader => label(Label::ExplorerTunnels),
        RowKind::Tunnel(id) => app.presets.iter().find(|p| p.id == *id).map(|p| p.name.clone()).unwrap_or_default(),
        RowKind::EnvironmentsHeader => label(Label::ExplorerEnvironments),
        RowKind::DefaultRules => label(Label::ExplorerDefaultRules),
        RowKind::Environment(id) => app.environment(*id).map(|e| e.name.clone()).unwrap_or_default(),
        RowKind::SessionsHeader => label(Label::ExplorerSessions),
        RowKind::Session(id) => app.session_preset(*id).map(|p| p.name.clone()).unwrap_or_default(),
        RowKind::ScriptsHeader => label(Label::ExplorerScripts),
        RowKind::ScriptFolder(p) => datarig_core::scripts::display_name(p, true).to_string(),
        _ => match row_node(app, row) {
            Some((tree, Node::Object(i, g, j))) => tree.object_name(i, g, j).map(|(_, name)| name).unwrap_or_default(),
            Some((tree, n)) => tree.schema_of(n).unwrap_or_default().to_string(),
            // Nothing is listed under the other rows.
            None => String::new(),
        },
    }
}

/// The path line of the `pinned` rows in `w` columns: where each part starts, its text and, for a
/// name, its row (see [`view::path`]).
pub(crate) fn path_parts(app: &App, rows: &[Row], pinned: &[usize], w: usize) -> Vec<(usize, String, Option<usize>)> {
    let names: Vec<String> = pinned.iter().map(|i| path_name(app, &rows[*i])).collect();
    view::path(&names, w).into_iter().map(|(x, text, k)| (x, text, k.map(|k| pinned[k]))).collect()
}

/// Draw the path line of the `pinned` rows on `line`: the selected row's name on `selected`, the
/// name of row `lit` (under the pointer) lit. Returns whether it lit one.
fn draw_path(
    app: &App,
    (rows, pinned): (&[Row], &[usize]),
    line: Rect,
    (sel, selected): (usize, Style),
    lit: Option<usize>,
    buf: &mut Buffer,
) -> bool {
    let th = theme::cur();
    let w = usize::from(line.width);
    buf.set_stringn(line.x, line.y, fit("", w, Align::Left), w, Style::new().bg(th.surface));
    let mut found = false;
    for (x, text, row) in path_parts(app, rows, pinned, w) {
        if x >= w {
            break;
        }
        let mut style = Style::new().fg(if row.is_some() { th.fg } else { th.fg_dim }).bg(th.surface);
        if row == Some(sel) {
            style = style.patch(selected);
        } else if row.is_some() && row == lit {
            style = style.patch(pinned_lit());
        }
        found |= row.is_some() && row == lit;
        put(buf, line.x + x as u16, line.y, &text, w - x, style);
    }
    found
}

/// A pinned row (or its name) under the pointer, as a lit arrow.
fn pinned_lit() -> Style {
    Style::new().fg(theme::cur().accent).add_modifier(Modifier::BOLD)
}

/// The explorer inside `area`; returns the hardware cursor while the filter is typed.
pub(crate) fn draw_explorer(app: &mut App, area: Rect, buf: &mut Buffer, focused: bool) -> Option<(u16, u16)> {
    let th = theme::cur();
    let rows = app.explorer_rows();
    let sel = app.explorer.index(&rows);
    let w = area.width as usize;
    let mut y = area.y;
    let bottom = area.y + area.height;
    let mut cursor = None;
    // The `/` filter line while it is typed or set.
    let filter_shown = app.explorer.filtering || !app.explorer.filter.text().is_empty();
    if filter_shown && area.height > 2 {
        let style = Style::new().fg(th.fg).bg(th.surface);
        buf.set_style(Rect::new(area.x, y, area.width, 1), style);
        put(buf, area.x, y, "/", 1, Style::new().fg(th.accent).bg(th.surface).add_modifier(Modifier::BOLD));
        let input = Rect::new(area.x + 2, y, area.width.saturating_sub(2), 1);
        let filtering = app.explorer.filtering;
        let cx = app.explorer.filter.render(input, buf, style, filtering, false, None);
        if filtering {
            cursor = Some((cx, y));
        }
        y += 1;
    }
    if y >= bottom {
        return cursor;
    }
    let (hover, on_pinned) = match app.pointer_hover() {
        Some(PointerOn::Arrow(x, y)) => (Some((x, y)), None),
        Some(PointerOn::Pinned(y, i)) => (None, Some((y, i))),
        _ => (None, None),
    };
    let mut lit = false;
    let list = Rect::new(area.x, y, area.width, bottom - y);
    app.explorer.area = list;
    let height = usize::from(list.height);
    // By the height with the filter's line, so that opening it changes nothing here.
    let folded = view::folds(area.height.into());
    app.explorer.folded = folded;
    let view = match app.explorer.detached {
        true => View::of(&rows, app.explorer.scroll, height, folded),
        false => View::showing(&rows, sel, app.explorer.scroll, height, folded),
    };
    app.explorer.scroll = view.scroll;
    for at in 0..height {
        let line = Rect::new(list.x, list.y + at as u16, list.width, 1);
        match view.line(at) {
            Line::Row(i) => lit |= draw_row(app, &rows[i], line, row_bg(&th, i == sel, focused), hover, buf),
            Line::Pinned(i) => {
                draw_row(app, &rows[i], line, row_bg(&th, i == sel, focused), None, buf);
                if on_pinned == Some((line.y, i)) {
                    lit = true;
                    if i != sel {
                        buf.set_style(line, pinned_lit());
                    }
                }
            }
            Line::Path => {
                let on = on_pinned.filter(|(y, _)| *y == line.y).map(|(_, i)| i);
                let selected = (sel, row_bg(&th, true, focused));
                lit |= draw_path(app, (&rows, &view.pinned), line, selected, on, buf);
            }
            Line::Rule => {
                put(buf, line.x, line.y, &"─".repeat(w), w, Style::new().fg(th.border).bg(th.bg));
            }
            Line::Blank => break,
        }
    }
    y += 1;
    let h = (bottom - y) as usize;
    let n = rows.len().saturating_sub(1);
    // An arrow or a pinned row lit by the last move that this frame draws elsewhere (or not at
    // all: the list scrolled, a row closed) is no longer under the pointer.
    if (hover.is_some() || on_pinned.is_some()) && !lit {
        app.pointer_on = None;
    }
    // Empty states: no profile at all (under the Connections head), or none matching the
    // filter.
    let head = usize::from(rows.get(1).is_some_and(|r| r.kind == RowKind::ConnectionsHeader));
    if n == head && h > 1 + head {
        let (title, hint) = if app.profiles.is_empty() {
            (
                app.i18n.label(Label::ExplorerEmptyTitle).to_string(),
                app.i18n.label(Label::ExplorerEmptyHint).to_string(),
            )
        } else {
            let query = app.explorer.filter.text().to_string();
            (app.i18n.msg(&Msg::ExplorerFilterNone { query }).to_string(), String::new())
        };
        let mut ly = y + 1 + head as u16;
        for (text, style) in [
            (title, Style::new().fg(th.fg).bg(th.bg).add_modifier(Modifier::BOLD)),
            (hint, Style::new().fg(th.fg_muted).bg(th.bg)),
        ] {
            for l in wrap_words(&text, w.saturating_sub(2)) {
                if ly >= bottom {
                    break;
                }
                put(buf, area.x + 1, ly, &clip(&l, w.saturating_sub(2)), w.saturating_sub(2), style);
                ly += 1;
            }
        }
    }
    cursor
}
