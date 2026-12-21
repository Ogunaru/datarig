//! A filter typed on a table tab that ends inside a token (a backslash, which MySQL and MariaDB
//! read as taking the parenthesis after it and the other engines cannot read; a backslash before
//! a multi-byte character; a quoted name, a string or a quoted variable name left open) is
//! refused, nothing is sent, and the tab goes on working, on a profile of every engine of the
//! registry. Completing such a text on the command line, and applying it from the filter dialog's
//! `WHERE` field, send nothing either.

use crate::common;

use common::*;
use datarig_core::config::Config;
use datarig_core::driver::{DbCommand, DbEvent};
use datarig_core::engine::EngineId;
use datarig_core::profile::ConnectionConfig;
use datarig_core::query::select_from;
use datarig_core::sql::dialect::{Dialect, Language, MySqlMode};
use datarig_i18n::Lang;
use datarig_tui::app::overlay::OverlayKind;
use datarig_tui::app::table_query::Field;
use datarig_tui::keymap::Ctx;
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Modifier;
use std::time::Duration;

/// The statements of the runs sent since the last look.
fn runs(h: &mut Harness) -> Vec<Vec<String>> {
    h.sent()
        .into_iter()
        .filter_map(|c| match c {
            DbCommand::Execute { statements, .. } => Some(statements),
            _ => None,
        })
        .collect()
}

/// Answer the active tab's current run with a page of three rows.
fn answer(h: &mut Harness) {
    let id = h.app.tab().exec.query_id;
    let index = h.app.tabs.active_index();
    let columns = Some(vec![meta("id", "int8", true, false)]);
    let rows = (0..3).map(|i| vec![Some(i.to_string())]).collect();
    h.tab_db(index, DbEvent::Page { id, columns, rows, more: false, elapsed: Duration::from_millis(2) });
}

/// A profile of engine `e` with `shop.users` open in dialect `d` and answered, nothing sent
/// since.
fn users(e: EngineId, d: Dialect) -> Harness {
    let driver = FakeDriver::default();
    let family = matches!(d, Dialect::MySql(_) | Dialect::MariaDb(_));
    driver.mysql.store(family, std::sync::atomic::Ordering::SeqCst);
    let mut p = ConnectionConfig::test_db();
    (p.name, p.driver) = ("local".into(), e.spec().key.into());
    let cfg = Config { connections: vec![p], ..Default::default() };
    let mut h = Harness::with_driver(&cfg, Lang::En, driver);
    h.db(DbEvent::Connected);
    h.db(DbEvent::Schemas(Ok(vec!["shop".into()])));
    h.db(DbEvent::Catalog(Ok(catalog())));
    h.key(KeyCode::BackTab);
    h.goto("shop");
    h.key(KeyCode::Char('l'));
    h.db(DbEvent::Objects { schema: "shop".into(), result: Ok((vec!["users".into()], Vec::new()).into()) });
    h.goto("users");
    h.key(KeyCode::Enter);
    assert!(h.app.tab().is_table(), "{d:?}");
    let index = h.app.tabs.active_index();
    h.tab_db(index, DbEvent::Language(Language::Sql(d)));
    h.tab_db(index, DbEvent::Connected);
    answer(&mut h);
    h.sent();
    h
}

fn status(h: &Harness) -> String {
    h.app.tab().status.as_ref().map(|n| n.render(&h.app.i18n).to_string()).unwrap_or_default()
}

/// Every engine of the registry, MySQL and MariaDB in the default sql mode and also with
/// `ANSI_QUOTES` and with `NO_BACKSLASH_ESCAPES`.
fn engines() -> Vec<(EngineId, Dialect)> {
    let m = MySqlMode::default();
    let modes = [m, MySqlMode { ansi_quotes: true, ..m }, MySqlMode { no_backslash_escapes: true, ..m }];
    let mut out = Vec::new();
    for e in EngineId::ALL {
        let Some(base) = e.spec().language.sql_dialect() else { continue };
        for mode in modes {
            let d = base.with_mode(mode);
            if !out.contains(&(*e, d)) {
                out.push((*e, d));
            }
        }
    }
    out
}

/// Texts that end inside a token on every engine (`\u{d55c}`: a character of three bytes).
const UNFINISHED: &[&str] = &["id = 1 \\\u{d55c}", "id = @'x", "id = N'\\", "[a\\"];

#[test]
fn a_filter_ending_inside_a_token_is_refused_and_the_tab_goes_on() {
    for (e, d) in engines() {
        let all = select_from(d, "shop", "users", &[]);
        let mut h = users(e, d);
        // Completion of the text on the command line first, then the filter itself.
        h.ctrl('k');
        h.type_text("where id = 1 \\");
        h.key(KeyCode::Tab);
        for _ in 0..2 {
            if h.cmdline().is_some() {
                h.key(KeyCode::Esc);
            }
        }
        assert!(h.cmdline().is_none(), "{d:?}");
        assert!(runs(&mut h).is_empty(), "{d:?}");
        h.command("where id = 1 \\");
        assert!(runs(&mut h).is_empty(), "{d:?}");
        assert!(status(&h).starts_with("Filter refused: "), "{d:?}: {}", status(&h));
        let refusal = h.app.tab().doc.table_query.as_ref().and_then(|q| q.refusal.clone()).expect("refusal");
        assert_eq!(refusal.field, Field::Where, "{d:?}");
        // MySQL and MariaDB read the backslash as taking the character after it, the other
        // engines cannot read it: either way the refusal marks it.
        assert_eq!(refusal.at, Some(7..8), "{d:?}");
        for text in UNFINISHED {
            h.command(&format!("where {text}"));
            assert!(runs(&mut h).is_empty(), "{d:?} {text:?}");
            assert!(status(&h).starts_with("Filter refused: "), "{d:?} {text:?}: {}", status(&h));
        }
        // The same text applied from the filter dialog's `WHERE` field.
        h.key(KeyCode::Tab);
        assert_eq!(h.app.key_context(), Ctx::Grid, "{d:?}");
        h.keys("f");
        h.keys("Q");
        h.keys("Q");
        assert_eq!(h.app.key_context(), Ctx::FilterDialogText, "{d:?}: the keys in the WHERE field");
        h.key(KeyCode::End);
        h.ctrl('u');
        h.type_text("id = 1 \\");
        h.key(KeyCode::Enter);
        assert!(runs(&mut h).is_empty(), "{d:?}");
        assert!(status(&h).starts_with("Filter refused: "), "{d:?}: {}", status(&h));
        for _ in 0..4 {
            if h.app.overlays.top().is_some() {
                h.key(KeyCode::Esc);
            }
        }
        assert!(!h.app.overlays.is_open(OverlayKind::FilterDialog), "{d:?}");
        // The tab still runs a filter.
        h.command("where id > 0");
        assert_eq!(runs(&mut h), vec![vec![format!("{all} WHERE (id > 0)")]], "{d:?}");
    }
}

/// The cells of the screen line holding `text` that are underlined, as one string.
fn underlined(h: &mut Harness, w: u16, hh: u16, text: &str) -> String {
    let term = h.draw(w, hh);
    let buf = term.backend().buffer();
    let screen = h.screen(w, hh);
    let y = screen.lines().position(|l| l.contains(text)).unwrap_or_else(|| panic!("{text:?} not on:\n{screen}"));
    (0..w)
        .filter(|&x| buf[(x, y as u16)].modifier.contains(Modifier::UNDERLINED))
        .map(|x| buf[(x, y as u16)].symbol().to_string())
        .collect()
}

/// A token the engine cannot read (the backslash on PostgreSQL, SQLite and SQL Server) and a
/// parameter with no value to bind (SQLite's `$a(` and `?`, PostgreSQL's `$1`) are refused with
/// their own reason, marked where they are: in the refusal of `:where`, and underlined in the
/// filter dialog's `WHERE` field when applied from there. Nothing is sent.
#[test]
fn an_unreadable_token_and_a_parameter_are_refused_where_they_are() {
    let unreadable = "the server cannot read the marked text";
    let parameter = "a parameter has no value to bind in a filter";
    for (e, text, mark, why) in [
        (EngineId::Postgres, "id = 1 \\", "\\", unreadable),
        (EngineId::Sqlite, "id = 1 \\", "\\", unreadable),
        (EngineId::SqlServer, "id = 1 \\", "\\", unreadable),
        (EngineId::Sqlite, "id = $a(", "$a(", parameter),
        (EngineId::Sqlite, "id > ? AND id < 9", "?", parameter),
        (EngineId::Postgres, "id = $1", "$1", parameter),
    ] {
        let d = e.spec().language.sql_dialect().expect("SQL test engine");
        let mut h = users(e, d);
        h.command(&format!("where {text}"));
        assert!(runs(&mut h).is_empty(), "{e:?} {text:?}");
        assert_eq!(status(&h), format!("Filter refused: {why}"), "{e:?} {text:?}");
        let refusal = h.app.tab().doc.table_query.as_ref().and_then(|q| q.refusal.clone()).expect("refusal");
        let at = text.find(mark).map(|i| i..i + mark.len());
        assert_eq!((refusal.field, refusal.at), (Field::Where, at), "{e:?} {text:?}");
        // The same text applied from the filter dialog: the part refused is underlined.
        h.key(KeyCode::Tab);
        h.keys("f");
        h.keys("Q");
        h.keys("Q");
        assert_eq!(h.app.key_context(), Ctx::FilterDialogText, "{e:?}");
        h.key(KeyCode::End);
        h.ctrl('u');
        h.type_text(text);
        h.key(KeyCode::Enter);
        assert!(runs(&mut h).is_empty(), "{e:?} {text:?}");
        assert_eq!(underlined(&mut h, 120, 34, text), mark, "{e:?} {text:?}\n{}", h.screen(120, 34));
        assert!(h.screen(120, 34).contains(why), "{e:?} {text:?}\n{}", h.screen(120, 34));
    }
}
