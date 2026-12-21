//! Exports to a file through the real `App` event path, with the fake driver and real files in
//! a scratch folder: the writer runs on its own thread, and its events are handed in with
//! `App::pump_exports` (headless). Every row of a result the server has more of runs its
//! statement again (`DbCommand::Export`, the test plays the session: it sends the batches into
//! the export's channel and answers `Exported`); the rows fetched and a selection are read from
//! the result. Each export ends with one message; a cancel or a failure keeps the rows written
//! so far in `<file>.partial`.

use crate::common;

use common::*;
use datarig_core::driver::{ColumnMeta, DbCommand, DbError, DbEvent, ExportBatch, ExportGuard, ExportRead, ExportSink};
use datarig_core::engine::EngineId;
use datarig_core::policy::Policy;
use datarig_i18n::Lang;
use datarig_tui::app::overlay::{ConfirmAction, OverlayKind};
use datarig_tui::app::tabs::TableRef;
use datarig_tui::widgets::editor::Editor;
use ratatui::crossterm::event::KeyCode;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// A new empty folder for a test's files.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("datarig-export-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn rows(from: usize, n: usize) -> Vec<Vec<Option<String>>> {
    (from..from + n)
        .map(|i| vec![Some(i.to_string()), if i % 7 == 0 { None } else { Some(format!("n\u{d55c}{i}, \"q\"")) }])
        .collect()
}

fn columns() -> Vec<ColumnMeta> {
    vec![meta("id", "int8", true, false), meta("name", "text", false, false)]
}

/// Run the statement under the cursor and answer with a first page of `n` rows (`more`: the
/// server has more).
fn first_page(h: &mut Harness, n: usize, more: bool) -> u64 {
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let index = h.app.tabs.active_index();
    h.tab_db(index, DbEvent::Page { id, columns: Some(columns()), rows: rows(0, n), more, elapsed: Duration::ZERO });
    id
}

/// Hand the writer's events in until `done` holds (or fail after [`WAIT`]).
fn pump_until(h: &mut Harness, what: &str, done: impl Fn(&Harness) -> bool) {
    let start = std::time::Instant::now();
    while !done(h) {
        assert!(
            start.elapsed() < WAIT,
            "waited for {what}: {}",
            h.app.tab().status.as_ref().map(|n| n.render(&h.app.i18n).to_string()).unwrap_or_default()
        );
        h.app.pump_exports(Duration::from_millis(50));
    }
}

/// The tab's status, as text.
fn status(h: &Harness) -> String {
    h.app.tab().status.as_ref().map(|n| n.render(&h.app.i18n).to_string()).unwrap_or_default()
}

/// The export command sent to the tab's session.
fn export_sent(h: &mut Harness) -> Option<(u64, String, ExportGuard, ExportSink)> {
    h.sent().into_iter().find_map(|c| match c {
        DbCommand::Export { id, sql, guard, sink, .. } => Some((id, sql, guard, sink)),
        _ => None,
    })
}

/// Wait for the export's statement (its file opened first).
fn wait_export(h: &mut Harness) -> (u64, String, ExportGuard, ExportSink) {
    let start = std::time::Instant::now();
    loop {
        if let Some(e) = export_sent(h) {
            return e;
        }
        assert!(start.elapsed() < WAIT, "no export was sent: {}", status(h));
        h.app.pump_exports(Duration::from_millis(50));
    }
}

/// Play the session: the columns and `rows` into `sink`, from a thread (the channel holds two
/// batches and the writer drains it).
fn stream(sink: ExportSink, batches: Vec<Vec<Vec<Option<String>>>>) -> std::thread::JoinHandle<bool> {
    std::thread::spawn(move || {
        if sink.blocking_send(ExportBatch::Columns(columns())).is_err() {
            return false;
        }
        for b in batches {
            if sink.blocking_send(ExportBatch::Rows(b)).is_err() {
                return false;
            }
        }
        true
    })
}

fn done(h: &Harness) -> bool {
    !h.app.exporting(h.app.tab().id)
}

#[test]
fn the_rows_fetched_go_to_a_csv_file_without_the_server() {
    let dir = scratch("fetched");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 300, true);
    h.sent();
    let path = dir.join("users.csv");
    h.command(&format!("export fetched {}", path.display()));
    pump_until(&mut h, "the end", done);
    assert!(h.sent().iter().all(|c| !matches!(c, DbCommand::Export { .. })), "nothing runs on the server");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut want = String::from("id,name\n");
    for r in rows(0, 300) {
        let name = r[1].as_ref().map(|n| format!("\"{}\"", n.replace('"', "\"\""))).unwrap_or_default();
        want.push_str(&format!("{},{name}\n", r[0].as_ref().unwrap()));
    }
    assert_eq!(text, want);
    assert!(!dir.join("users.csv.partial").exists());
    let s = status(&h);
    assert!(s.starts_with("Exported 300 rows to ") && s.contains("users.csv"), "{s}");
    assert_eq!(h.app.pump_exports(Duration::from_millis(100)), 0, "one terminal event, nothing after it");
}

#[test]
fn every_row_streams_from_the_session_into_the_file() {
    let dir = scratch("all");
    let mut h = Harness::connected(Lang::En);
    let qid = first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("all.json");
    h.command(&format!("export {}", path.display()));
    let (id, sql, guard, sink) = wait_export(&mut h);
    assert_eq!((id, guard), (qid, ExportGuard::Repeatable), "on the allowlist: not asked");
    assert_eq!(sql, "SELECT * FROM shop.users WHERE id <= 8");
    assert!(h.app.tab_busy(h.app.tab().id), "the tab is busy while its session exports");
    // A run is refused meanwhile.
    h.ctrl('e');
    assert!(h.sent().iter().all(|c| !matches!(c, DbCommand::Execute { .. })));
    let feeder = stream(sink, vec![rows(0, 2_000), rows(2_000, 2_000), rows(4_000, 1_234)]);
    assert!(feeder.join().unwrap());
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 5_234, last: None, complete: true }), cancelled: false },
    );
    assert!(h.app.tab().exec.running.is_none());
    pump_until(&mut h, "the end", done);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let items = v.as_array().unwrap();
    assert_eq!(items.len(), 5_234);
    assert_eq!(items[5_233]["id"], serde_json::json!(5233));
    assert_eq!(items[1]["name"], serde_json::json!("n\u{d55c}1, \"q\""));
    assert!(items[7]["name"].is_null());
    assert!(status(&h).starts_with("Exported 5,234 rows to "), "{}", status(&h));
}

#[test]
fn a_cancel_keeps_the_rows_so_far_in_a_well_formed_partial_file() {
    let dir = scratch("cancel");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("part.json");
    h.command(&format!("export all {}", path.display()));
    let (id, _, _, sink) = wait_export(&mut h);
    let feeder = stream(sink, vec![rows(0, 50)]);
    assert!(feeder.join().unwrap());
    h.ctrl('c');
    assert!(h.session_cancelled(1), "the session's statement is cancelled");
    h.tab_db(0, DbEvent::Exported { id, result: Err(DbError::Cancelled), cancelled: true });
    pump_until(&mut h, "the end", done);
    assert!(!path.exists(), "nothing at the path");
    let partial = dir.join("part.json.partial");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&partial).unwrap()).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 50, "a closed JSON array of the rows written");
    let s = status(&h);
    assert!(s.starts_with("Export cancelled after 50 rows; they are in ") && s.contains("part.json.partial"), "{s}");
    assert_eq!(h.app.pump_exports(Duration::from_millis(100)), 0, "one terminal event");
    // A partial file in the way stops the next export before anything runs.
    h.command(&format!("export all {}", path.display()));
    pump_until(&mut h, "the end", done);
    assert!(export_sent(&mut h).is_none());
    assert!(status(&h).contains("in the way"), "{}", status(&h));
}

#[test]
fn a_file_at_the_path_asks_and_enter_keeps_it() {
    let dir = scratch("exists");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, false);
    h.sent();
    let path = dir.join("keep.csv");
    std::fs::write(&path, "mine\n").unwrap();
    h.command(&format!("export {}", path.display()));
    pump_until(&mut h, "the question", |h| h.overlay_kind() == Some(OverlayKind::Confirm));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportReplace));
    // It opened by itself: keys typed as it came up do nothing.
    h.key(KeyCode::Char('y'));
    assert_eq!(h.overlay_kind(), Some(OverlayKind::Confirm), "not armed yet");
    h.draw(160, 45);
    h.advance(Duration::from_secs(1));
    h.key(KeyCode::Enter);
    assert_eq!(h.overlay_kind(), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine\n", "Enter keeps the file");
    assert!(status(&h).contains("the file is kept"), "{}", status(&h));
    assert!(!h.app.exporting(h.app.tab().id));
    // `y` replaces it.
    h.command(&format!("export {}", path.display()));
    pump_until(&mut h, "the question", |h| h.overlay_kind() == Some(OverlayKind::Confirm));
    h.draw(160, 45);
    h.advance(Duration::from_secs(1));
    h.key(KeyCode::Char('y'));
    pump_until(&mut h, "the end", done);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("id,name\n0,") && text.lines().count() == 11, "{text}");
}

/// The question shows the statement it runs again whole: every line of it, as it is sent.
#[test]
fn the_question_shows_the_whole_statement_it_runs_again() {
    let dir = scratch("rerun-lines");
    let mut h = Harness::connected(Lang::En);
    let sql = "SELECT random() AS id,\n       'x' AS name\nFROM generate_series(1, 5000)";
    h.app.tab_mut().editor = Editor::new(sql);
    first_page(&mut h, 100, true);
    h.sent();
    h.command(&format!("export {}", dir.join("r.csv").display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    let screen = h.screen(160, 45);
    for line in sql.lines() {
        assert!(screen.contains(&format!("│   {line}")), "{line}\n{screen}");
    }
    h.key(KeyCode::Char('n'));
    assert!(export_sent(&mut h).is_none());
}

#[test]
fn a_statement_off_the_allowlist_asks_and_says_it_runs_again() {
    let dir = scratch("rerun");
    let mut h = Harness::connected(Lang::En);
    h.app.tab_mut().editor = Editor::new("SELECT random() AS id, 'x' AS name FROM generate_series(1, 5000)");
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("r.csv");
    h.command(&format!("export {}", path.display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    let screen = h.screen(200, 50);
    assert!(screen.contains("Export every row?"), "{screen}");
    assert!(screen.contains("runs the statement again") && screen.contains("random"), "{screen}");
    // Enter cancels.
    h.key(KeyCode::Enter);
    assert!(export_sent(&mut h).is_none());
    assert_eq!(status(&h), "Export not started");
    assert!(!dir.join("r.csv.partial").exists() && !path.exists());
    // `y` runs it, guarded as confirmed.
    h.command(&format!("export {}", path.display()));
    h.key(KeyCode::Char('y'));
    let (id, _, guard, sink) = wait_export(&mut h);
    assert_eq!(guard, ExportGuard::Confirmed);
    stream(sink, vec![rows(0, 3)]).join().unwrap();
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 3, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 4);
}

#[test]
fn a_read_only_environment_asks_with_the_lock_and_then_exports() {
    let dir = scratch("read-only");
    let mut h = Harness::connected(Lang::En);
    h.app.policies.insert("default", Policy { read_only: true, ..Policy::default() });
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("ro.csv");
    h.command(&format!("export {}", path.display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    let screen = h.screen(220, 50);
    assert!(screen.contains("read lock") && screen.contains("Environment: default"), "{screen}");
    h.key(KeyCode::Char('y'));
    let (id, _, guard, sink) = wait_export(&mut h);
    assert_eq!(guard, ExportGuard::Repeatable);
    stream(sink, vec![rows(0, 5)]).join().unwrap();
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 5, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 6);
}

#[test]
fn inside_the_users_transaction_it_reads_there_and_says_so() {
    let dir = scratch("in-tx");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.tab_db(0, DbEvent::Block(true));
    h.tab_db(0, DbEvent::TxOpen(true));
    h.sent();
    let path = dir.join("tx.csv");
    h.command(&format!("export {}", path.display()));
    let (id, _, _, sink) = wait_export(&mut h);
    let s = status(&h);
    assert!(s.contains("inside your open transaction"), "{s}");
    stream(sink, vec![rows(0, 1)]).join().unwrap();
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 1, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    assert!(path.exists());
    // An aborted transaction refuses it before anything runs.
    h.tab_db(0, DbEvent::TxAborted(true));
    h.command(&format!("export {}", dir.join("no.csv").display()));
    assert!(status(&h).contains("aborted"), "{}", status(&h));
    assert!(!h.app.exporting(h.app.tab().id));
}

/// The question closes by itself when its session ends: a `y` pressed as it closes is ignored
/// for a moment and said, never the grid's (`y` copies the cell over the clipboard); a moment
/// later it copies again.
#[test]
fn a_y_as_the_question_closes_by_itself_is_ignored() {
    let dir = scratch("closes");
    let mut h = Harness::connected(Lang::En);
    h.app.tab_mut().editor = Editor::new("SELECT random() AS id, 'x' AS name FROM generate_series(1, 5000)");
    first_page(&mut h, 100, true);
    h.app.focus = datarig_tui::app::Focus::Results;
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    h.sent();
    h.command(&format!("export {}", dir.join("r.csv").display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    assert_eq!(h.overlay_kind(), None, "the question closed");
    let closed = h.app.i18n.label(datarig_i18n::Label::ExportStale).to_string();
    h.key(KeyCode::Char('y'));
    assert_eq!(clip.last(), None, "nothing copied");
    let ignored = datarig_i18n::Msg::EditAskIgnored { said: closed, key: "y".into() };
    assert_eq!(h.app.transient.as_ref().map(|(n, _)| n.msg.clone()), Some(ignored));
    assert!(export_sent(&mut h).is_none());
    h.advance(datarig_tui::app::edit::ANSWER_GUARD);
    h.key(KeyCode::Char('y'));
    assert!(clip.last().is_some(), "a moment later y copies the cell");
}

/// The guard holds with the focus in the explorer too: `n` (a new connection) and `c` (a copy
/// of the profile) pressed as the question closes by itself do nothing but say so; a moment
/// later `n` opens the form again.
#[test]
fn an_answer_key_as_the_question_closes_does_nothing_in_the_explorer() {
    let dir = scratch("closes-tree");
    let mut h = Harness::connected(Lang::En);
    h.app.tab_mut().editor = Editor::new("SELECT random() AS id, 'x' AS name FROM generate_series(1, 5000)");
    first_page(&mut h, 100, true);
    h.sent();
    h.command(&format!("export {}", dir.join("r.csv").display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    h.app.focus = datarig_tui::app::Focus::Tree;
    let profiles = h.app.profiles.len();
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    assert_eq!(h.overlay_kind(), None, "the question closed");
    let closed = h.app.i18n.label(datarig_i18n::Label::ExportStale).to_string();
    for key in ['n', 'c'] {
        h.key(KeyCode::Char(key));
        assert_eq!(h.overlay_kind(), None, "{key}: no form opens");
        assert_eq!(h.app.profiles.len(), profiles, "{key}: no profile is added");
        let ignored = datarig_i18n::Msg::EditAskIgnored { said: closed.clone(), key: key.to_string() };
        assert_eq!(h.app.transient.as_ref().map(|(n, _)| n.msg.clone()), Some(ignored), "{key}");
    }
    h.advance(datarig_tui::app::edit::ANSWER_GUARD);
    h.key(KeyCode::Char('n'));
    assert!(h.overlay_kind().is_some(), "a moment later n opens the new-connection form");
}

#[test]
fn a_lost_session_ends_the_export_with_the_rows_so_far() {
    let dir = scratch("lost");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("lost.md");
    h.command(&format!("export {}", path.display()));
    let (_, _, _, sink) = wait_export(&mut h);
    stream(sink, vec![rows(0, 20)]).join().unwrap();
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    pump_until(&mut h, "the end", done);
    let s = status(&h);
    assert!(s.starts_with("Export failed after 20 rows: the tab's session ended"), "{s}");
    let text = std::fs::read_to_string(dir.join("lost.md.partial")).unwrap();
    assert_eq!(text.lines().count(), 22, "the Markdown header and the rows so far");
}

#[test]
fn a_failed_statement_says_why_and_a_late_answer_changes_nothing() {
    let dir = scratch("failed");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("f.xml");
    h.command(&format!("export {}", path.display()));
    let (id, _, _, sink) = wait_export(&mut h);
    drop(sink);
    // Another id is not this export's answer.
    h.tab_db(
        0,
        DbEvent::Exported {
            id: id + 5,
            result: Ok(ExportRead { rows: 0, last: None, complete: true }),
            cancelled: false,
        },
    );
    assert!(h.app.tab().exec.running.is_some());
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Err(DbError::Server("ERROR: permission denied".into())), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    assert_eq!(status(&h), "Export failed: ERROR: permission denied");
    assert!(!dir.join("f.xml.partial").exists(), "no row: nothing kept");
}

#[test]
fn a_table_tab_is_read_in_chunks_by_its_key() {
    let dir = scratch("keyset");
    let mut h = Harness::connected(Lang::En);
    let table = TableRef { schema: "shop".into(), name: "users".into() };
    h.app.tab_mut().editor = Editor::new("SELECT * FROM \"shop\".\"users\"");
    h.app.tab_mut().doc.table = Some(table);
    h.ctrl('e');
    let qid = h.app.tab().exec.query_id;
    let cols: Vec<ColumnMeta> = ["id", "email", "name", "nickname", "profile"]
        .iter()
        .enumerate()
        .map(|(i, n)| meta_from(n, if i == 0 { "int8" } else { "text" }, i == 0, USERS, i as i16 + 1))
        .collect();
    let row = |i: usize| vec![Some(i.to_string()), Some(format!("u{i}@x")), Some("n".into()), None, None];
    h.tab_db(
        0,
        DbEvent::Page {
            id: qid,
            columns: Some(cols.clone()),
            rows: (0..10).map(row).collect(),
            more: true,
            elapsed: Duration::ZERO,
        },
    );
    h.sent();
    let path = dir.join("users.jsonl");
    h.command(&format!("export {}", path.display()));
    // The table's key comes from its structure, asked first.
    let asked = h.sent();
    assert!(
        asked
            .iter()
            .any(|c| matches!(c, DbCommand::LoadStructure { schema, table } if schema == "shop" && table == "users")),
        "{asked:?}"
    );
    h.meta_db(
        "local-pg",
        DbEvent::Structure { schema: "shop".into(), table: "users".into(), result: Ok(Box::new(users_structure())) },
    );
    assert_eq!(h.overlay_kind(), None, "a keyset export is not asked");
    let (id, sql, guard, sink) = wait_export(&mut h);
    assert_eq!(guard, ExportGuard::Keyset);
    assert_eq!(sql, "SELECT * FROM \"shop\".\"users\" ORDER BY \"id\" LIMIT 10000");
    let s = status(&h);
    assert!(s.contains("shop.users is read in chunks by its key"), "{s}");
    // A full chunk: the next one starts after its last key.
    let send = |sink: ExportSink, from: usize, n: usize| {
        let batch: Vec<Vec<Option<String>>> = (from..from + n).map(row).collect();
        std::thread::spawn(move || {
            sink.blocking_send(ExportBatch::Columns(
                ["id", "email", "name", "nickname", "profile"].iter().map(|n| meta(n, "text", false, false)).collect(),
            ))
            .unwrap();
            for c in batch.chunks(2_000) {
                sink.blocking_send(ExportBatch::Rows(c.to_vec())).unwrap();
            }
        })
        .join()
        .unwrap();
    };
    send(sink, 0, 10_000);
    let last = Some(row(9_999));
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 10_000, last, complete: true }), cancelled: false },
    );
    let (id2, sql2, guard2, sink2) = export_sent(&mut h).expect("the next chunk");
    assert_eq!((id2, guard2), (id, ExportGuard::Keyset));
    assert_eq!(
        sql2,
        "SELECT * FROM \"shop\".\"users\" WHERE \"id\" OPERATOR(pg_catalog.>) 9999 ORDER BY \"id\" LIMIT 10000"
    );
    assert!(h.app.tab_busy(h.app.tab().id));
    send(sink2, 10_000, 1_500);
    h.tab_db(
        0,
        DbEvent::Exported {
            id,
            result: Ok(ExportRead { rows: 1_500, last: Some(row(11_499)), complete: true }),
            cancelled: false,
        },
    );
    assert!(export_sent(&mut h).is_none(), "a short chunk is the last");
    pump_until(&mut h, "the end", done);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 11_500);
    let ids: Vec<u64> =
        text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["id"].as_u64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "every row once, in key order");
}

#[test]
fn the_default_path_is_in_downloads_under_home_or_home_itself() {
    let home = scratch("home");
    let mut h = Harness::connected(Lang::En);
    let env_home = home.display().to_string();
    h.app.set_env_lookup(std::sync::Arc::new(move |k: &str| (k == "HOME").then(|| env_home.clone())));
    first_page(&mut h, 3, false);
    h.sent();
    // No Downloads folder: the home folder.
    h.command("export fetched");
    pump_until(&mut h, "the end", done);
    let files = |dir: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".csv"))
            .collect();
        v.sort();
        v
    };
    let at_home = files(&home);
    assert_eq!(at_home.len(), 1, "{at_home:?}");
    let name = &at_home[0];
    // `console 1-YYYYMMDD-HHMMSS.csv`
    assert!(name.starts_with("console 1-") && name.len() == "console 1-".len() + 15 + 4, "{name}");
    std::fs::create_dir_all(home.join("Downloads")).unwrap();
    h.command("export json_pretty fetched");
    pump_until(&mut h, "the end", done);
    // `json_pretty` names the format; the path is the default (a `.json` file).
    let downloads: Vec<String> = std::fs::read_dir(home.join("Downloads"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(downloads.len() == 1 && downloads[0].ends_with(".json"), "{downloads:?}");
}

#[test]
fn the_command_says_what_it_does_not_understand() {
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 3, false);
    h.command("export avro");
    let err = h.cmdline().and_then(|c| c.error.clone()).map(|n| n.render(&h.app.i18n).to_string());
    assert!(err.as_deref().is_some_and(|e| e.starts_with("Unknown export format: avro")), "{err:?}");
    h.key(KeyCode::Esc);
    h.command("export all out.txt");
    let err = h.cmdline().and_then(|c| c.error.clone()).map(|n| n.render(&h.app.i18n).to_string());
    assert!(err.as_deref().is_some_and(|e| e.contains("Which format is")), "{err:?}");
}

#[test]
fn a_selection_exports_its_range_only() {
    let dir = scratch("selection");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 50, true);
    h.key(KeyCode::Tab);
    // Rows 1–3 of the first column.
    h.keys("jvjj");
    let path = dir.join("sel.tsv");
    h.command(&format!("export selection {}", path.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "id\n1\n2\n3\n");
}

#[test]
fn sql_statements_follow_the_rules_of_a_copy() {
    let dir = scratch("sql");
    let mut h = Harness::connected(Lang::En);
    h.db(DbEvent::Keys(Ok(shop_keys())));
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let cols = vec![meta_from("id", "int8", true, USERS, 1), meta_from("name", "text", false, USERS, 3)];
    let rows = vec![vec![Some("1".into()), Some("O'Neil".into())], vec![Some("2".into()), None]];
    h.tab_db(0, DbEvent::Page { id, columns: Some(cols), rows, more: false, elapsed: Duration::ZERO });
    let insert = dir.join("u.sql");
    h.command(&format!("export {}", insert.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(
        std::fs::read_to_string(&insert).unwrap(),
        "INSERT INTO \"shop\".\"users\" (\"id\", \"name\") VALUES (1, 'O''Neil');\n\
         INSERT INTO \"shop\".\"users\" (\"id\", \"name\") VALUES (2, NULL);\n"
    );
    let update = dir.join("u2.sql");
    h.command(&format!("export update {}", update.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(
        std::fs::read_to_string(&update).unwrap(),
        "UPDATE \"shop\".\"users\" SET \"name\" = 'O''Neil' WHERE \"id\" = 1;\n\
         UPDATE \"shop\".\"users\" SET \"name\" = NULL WHERE \"id\" = 2;\n"
    );
    // Without the key in the result, UPDATE is refused with the copy's reason.
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let cols = vec![meta_from("name", "text", false, USERS, 3)];
    h.tab_db(
        0,
        DbEvent::Page {
            id,
            columns: Some(cols),
            rows: vec![vec![Some("x".into())]],
            more: false,
            elapsed: Duration::ZERO,
        },
    );
    let refused = dir.join("u3.sql");
    h.command(&format!("export update {}", refused.display()));
    assert!(!h.app.exporting(h.app.tab().id));
    let flash = h.app.transient.as_ref().map(|(n, _)| n.render(&h.app.i18n).to_string()).unwrap_or_default();
    assert!(flash.contains("primary key"), "{flash}");
    assert!(!refused.exists());
}

#[test]
fn a_cancel_while_the_file_opens_asks_nothing_more() {
    let dir = scratch("cancel-early");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, false);
    h.sent();
    let path = dir.join("there.csv");
    std::fs::write(&path, "mine\n").unwrap();
    h.command(&format!("export {}", path.display()));
    // Cancelled before the writer said anything: the file in the way asks nothing.
    h.ctrl('c');
    pump_until(&mut h, "the end", done);
    assert_eq!(h.overlay_kind(), None);
    assert!(status(&h).starts_with("Export cancelled before any row"), "{}", status(&h));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine\n");
}

#[test]
fn a_session_that_never_closes_its_channel_does_not_keep_the_writer() {
    let dir = scratch("wedged");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    let path = dir.join("w.csv");
    h.command(&format!("export {}", path.display()));
    let (_, _, _, sink) = wait_export(&mut h);
    sink.blocking_send(ExportBatch::Columns(columns())).unwrap();
    sink.blocking_send(ExportBatch::Rows(rows(0, 3))).unwrap();
    // The session is lost; its end of the channel stays open (a wedged driver).
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    pump_until(&mut h, "the end", done);
    assert!(status(&h).starts_with("Export failed after 3 rows: the tab's session ended"), "{}", status(&h));
    assert_eq!(std::fs::read_to_string(dir.join("w.csv.partial")).unwrap().lines().count(), 4);
    drop(sink);
}

#[test]
fn a_question_that_comes_later_is_not_asked_over_another() {
    use datarig_core::policy::Confirm;
    let dir = scratch("two-questions");
    let mut h = Harness::connected(Lang::En);
    // Every write asks: a streaming export asks too.
    h.app.policies.insert("default", Policy { confirm: Confirm::Writes, ..Policy::default() });
    // Tab 1, a table tab: its export waits for the table's structure.
    h.app.tab_mut().editor = Editor::new("SELECT * FROM \"shop\".\"users\"");
    h.app.tab_mut().doc.table = Some(TableRef { schema: "shop".into(), name: "users".into() });
    first_page(&mut h, 10, true);
    h.command(&format!("export {}", dir.join("a.csv").display()));
    let first = h.app.tab().id;
    // Tab 2: a file in the way asks to replace it.
    h.ctrl('t');
    h.app.tab_mut().editor = Editor::new("SELECT 1");
    first_page(&mut h, 3, false);
    let there = dir.join("b.csv");
    std::fs::write(&there, "mine\n").unwrap();
    h.command(&format!("export {}", there.display()));
    pump_until(&mut h, "the question", |h| h.overlay_kind() == Some(OverlayKind::Confirm));
    // The structure comes: tab 1's question would open over tab 2's.
    h.meta_db(
        "local-pg",
        DbEvent::Structure { schema: "shop".into(), table: "users".into(), result: Err(DbError::Locked) },
    );
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportReplace), "still tab 2's");
    assert!(!h.app.exporting(first));
    let t1 = h.app.tabs.get(first).and_then(|t| t.status.as_ref()).map(|n| n.render(&h.app.i18n).to_string());
    assert!(t1.as_deref().is_some_and(|s| s.contains("another question is open")), "{t1:?}");
}

/// A table tab whose query is the table's own, with a page of `n` rows.
fn table_tab(h: &mut Harness, n: usize) {
    h.app.tab_mut().editor = Editor::new("SELECT * FROM \"shop\".\"users\"");
    h.app.tab_mut().doc.table = Some(TableRef { schema: "shop".into(), name: "users".into() });
    first_page(h, n, true);
    h.sent();
}

/// The active tab's status and its run's notes.
fn said(h: &Harness) -> Vec<String> {
    let t = h.app.tab();
    t.exec.run.notes.iter().chain(t.status.iter()).map(|n| n.render(&h.app.i18n).to_string()).collect()
}

#[test]
fn a_run_while_the_tables_key_is_read_ends_the_export_with_a_word() {
    let dir = scratch("key-then-run");
    let mut h = Harness::connected(Lang::En);
    table_tab(&mut h, 10);
    h.command(&format!("export {}", dir.join("k.csv").display()));
    assert!(h.app.exporting(h.app.tab().id));
    // Another run changes the result before the key comes.
    first_page(&mut h, 5, false);
    assert!(!h.app.exporting(h.app.tab().id));
    assert!(said(&h).iter().any(|s| s.starts_with("Not exported")), "{:?}", said(&h));
}

#[test]
fn a_lost_session_under_the_question_ends_the_export_with_a_word() {
    let dir = scratch("lost-question");
    let mut h = Harness::connected(Lang::En);
    h.app.tab_mut().editor = Editor::new("SELECT random() AS id, 'x' AS name FROM generate_series(1, 5000)");
    first_page(&mut h, 10, true);
    h.command(&format!("export {}", dir.join("q.csv").display()));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    assert!(!h.app.exporting(h.app.tab().id));
    assert!(h.app.overlays.confirm().is_none());
    assert!(said(&h).iter().any(|s| s.starts_with("Not exported")), "{:?}", said(&h));
}

#[test]
fn without_a_metadata_session_a_table_tab_exports_with_one_statement() {
    let dir = scratch("no-meta");
    let mut h = Harness::connected(Lang::En);
    table_tab(&mut h, 10);
    // Waiting for the key when the metadata session goes: one statement instead.
    h.command(&format!("export {}", dir.join("a.csv").display()));
    h.meta_db("local-pg", DbEvent::Lost { error: DbError::Closed });
    let (id, _, guard, sink) = wait_export(&mut h);
    assert_eq!(guard, ExportGuard::Repeatable);
    drop(sink);
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 0, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    // No metadata session at all when it starts: one statement at once.
    h.command(&format!("export {}", dir.join("b.csv").display()));
    let sent = wait_export(&mut h);
    assert_eq!(sent.2, ExportGuard::Repeatable);
}

#[test]
fn a_folder_is_not_a_file_to_export_to() {
    let dir = scratch("folder");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    h.command(&format!("export csv {}", dir.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(h.overlay_kind(), None, "no question about replacing a folder");
    assert!(export_sent(&mut h).is_none(), "nothing ran");
    assert!(status(&h).contains("is a folder"), "{}", status(&h));
    assert!(!PathBuf::from(format!("{}.partial", dir.display())).exists());
}

#[test]
fn a_statement_run_again_for_the_export_is_in_the_messages() {
    let dir = scratch("note");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    h.command(&format!("export {}", dir.join("n.csv").display()));
    let (id, _, _, sink) = wait_export(&mut h);
    assert!(
        said(&h)
            .iter()
            .any(|s| s.starts_with("Runs again for the export: ")
                && s.contains("SELECT * FROM shop.users WHERE id <= 8")),
        "{:?}",
        said(&h)
    );
    drop(sink);
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 0, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
}

#[test]
fn a_writer_that_fails_sends_no_cancel_to_the_server() {
    let dir = scratch("no-cancel");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    h.command(&format!("export {}", dir.join("c.csv").display()));
    let (_, _, _, sink) = wait_export(&mut h);
    // Other columns than the result's: the writer stops.
    sink.blocking_send(ExportBatch::Columns(vec![meta("other", "text", false, false)])).unwrap();
    pump_until(&mut h, "the end", done);
    assert!(status(&h).contains("columns changed"), "{}", status(&h));
    assert!(!h.session_cancelled(1), "the session stops reading on its own");
}

#[test]
fn a_cancelled_export_whose_session_closes_says_cancelled_at_once() {
    let dir = scratch("cancel-closed");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    h.command(&format!("export {}", dir.join("x.csv").display()));
    let (_, _, _, sink) = wait_export(&mut h);
    h.ctrl('c');
    // The session never answers the cancel and is closed; its channel stays open.
    h.tab_db(0, DbEvent::Lost { error: DbError::Closed });
    assert!(!h.app.exporting(h.app.tab().id), "forgotten at once");
    assert!(status(&h).starts_with("Export cancelled"), "{}", status(&h));
    // The writer's own late word changes nothing.
    h.app.pump_exports(Duration::from_millis(300));
    assert!(status(&h).starts_with("Export cancelled"), "{}", status(&h));
    drop(sink);
}

#[test]
fn csv_options_of_the_command_shape_the_file() {
    let dir = scratch("csv-options");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 3, false);
    h.sent();
    let path = dir.join("o.csv");
    h.command(&format!("export csv fetched delim=; quote=never header=off null=NULL {}", path.display()));
    pump_until(&mut h, "the end", done);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().next(), Some("0;NULL"), "{text}");
    assert!(text.contains("1;n\u{d55c}1, \"q\""), "{text}");
    assert!(status(&h).contains("values without the quotes they need"), "{}", status(&h));
}

#[test]
fn quitting_ends_the_exports_files() {
    let dir = scratch("quit");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    h.command(&format!("export {}", dir.join("q.json").display()));
    let (_, _, _, sink) = wait_export(&mut h);
    sink.blocking_send(ExportBatch::Columns(columns())).unwrap();
    sink.blocking_send(ExportBatch::Rows(rows(0, 5))).unwrap();
    // Quit anyway: the export stops and its file is ended before the app goes.
    h.app.quit_on_signal();
    assert!(h.app.quit);
    assert!(!h.app.exporting(h.app.tab().id));
    let partial = dir.join("q.json.partial");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&partial).unwrap()).unwrap();
    assert_eq!(v.as_array().map(Vec::len), Some(5), "a closed array of what was written");
    drop(sink);
}

/// The notes of the active tab's run that say a statement runs again for an export.
fn runs_again(h: &Harness) -> usize {
    said(h).iter().filter(|s| s.starts_with("Runs again for the export: ")).count()
}

#[test]
fn a_statement_is_said_to_run_again_only_when_it_is_sent_and_once() {
    let dir = scratch("note-once");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    let path = dir.join("there.csv");
    std::fs::write(&path, "mine\n").unwrap();
    // Declined: nothing ran, nothing is said to.
    h.command(&format!("export {}", path.display()));
    pump_until(&mut h, "the question", |h| h.overlay_kind() == Some(OverlayKind::Confirm));
    h.draw(160, 45);
    h.advance(Duration::from_secs(1));
    h.key(KeyCode::Enter);
    assert_eq!(runs_again(&h), 0, "{:?}", said(&h));
    // A path conflict (a folder): nothing ran.
    h.command(&format!("export csv {}", dir.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(runs_again(&h), 0, "{:?}", said(&h));
    // Replaced: it runs, said once.
    h.command(&format!("export {}", path.display()));
    pump_until(&mut h, "the question", |h| h.overlay_kind() == Some(OverlayKind::Confirm));
    h.draw(160, 45);
    h.advance(Duration::from_secs(1));
    h.key(KeyCode::Char('y'));
    let (id, _, _, sink) = wait_export(&mut h);
    assert_eq!(runs_again(&h), 1, "{:?}", said(&h));
    drop(sink);
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 0, last: None, complete: true }), cancelled: false },
    );
    pump_until(&mut h, "the end", done);
    assert_eq!(runs_again(&h), 1, "{:?}", said(&h));
}

#[test]
fn a_chunk_that_would_repeat_the_one_before_ends_the_export() {
    let dir = scratch("no-progress");
    let mut h = Harness::connected(Lang::En);
    let table = TableRef { schema: "shop".into(), name: "users".into() };
    h.app.tab_mut().editor = Editor::new("SELECT * FROM \"shop\".\"users\"");
    h.app.tab_mut().doc.table = Some(table);
    h.ctrl('e');
    let qid = h.app.tab().exec.query_id;
    let cols: Vec<ColumnMeta> = ["id", "email", "name", "nickname", "profile"]
        .iter()
        .enumerate()
        .map(|(i, n)| meta_from(n, if i == 0 { "int8" } else { "text" }, i == 0, USERS, i as i16 + 1))
        .collect();
    let row = |i: usize| vec![Some(i.to_string()), Some(format!("u{i}@x")), Some("n".into()), None, None];
    h.tab_db(
        0,
        DbEvent::Page { id: qid, columns: Some(cols), rows: vec![row(0)], more: true, elapsed: Duration::ZERO },
    );
    h.sent();
    h.command(&format!("export {}", dir.join("p.csv").display()));
    h.meta_db(
        "local-pg",
        DbEvent::Structure { schema: "shop".into(), table: "users".into(), result: Ok(Box::new(users_structure())) },
    );
    let (id, _, _, sink) = wait_export(&mut h);
    drop(sink);
    // A full chunk ending at key 7, twice: the second would ask for the same rows again.
    let full = || Ok(ExportRead { rows: 10_000, last: Some(row(7)), complete: true });
    h.tab_db(0, DbEvent::Exported { id, result: full(), cancelled: false });
    let (_, _, _, sink) = export_sent(&mut h).expect("the next chunk");
    drop(sink);
    h.tab_db(0, DbEvent::Exported { id, result: full(), cancelled: false });
    assert!(export_sent(&mut h).is_none(), "not asked again");
    pump_until(&mut h, "the end", done);
    assert!(status(&h).contains("the next chunk could not be asked for"), "{}", status(&h));
}

#[test]
fn quitting_stops_an_export_whose_session_keeps_sending() {
    let dir = scratch("quit-flood");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 100, true);
    h.sent();
    h.command(&format!("export {}", dir.join("f.json").display()));
    let (_, _, _, sink) = wait_export(&mut h);
    // A session that always has rows ready, until the writer goes.
    let feeder = std::thread::spawn(move || {
        if sink.blocking_send(ExportBatch::Columns(columns())).is_err() {
            return;
        }
        let batch = rows(0, 2_000);
        while sink.blocking_send(ExportBatch::Rows(batch.clone())).is_ok() {}
    });
    std::thread::sleep(Duration::from_millis(100));
    h.app.quit_on_signal();
    assert!(h.app.quit);
    // The writer took the cancel between two batches and closed the array.
    let partial = dir.join("f.json.partial");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&partial).unwrap()).unwrap();
    assert!(v.as_array().is_some_and(|a| !a.is_empty()));
    feeder.join().unwrap();
}

#[test]
fn a_question_the_lost_metadata_session_opens_takes_no_key_typed_as_it_comes() {
    let dir = scratch("meta-lost-ask");
    let mut h = Harness::connected(Lang::En);
    h.app.policies.insert("default", Policy { read_only: true, ..Policy::default() });
    table_tab(&mut h, 10);
    h.command(&format!("export {}", dir.join("a.csv").display()));
    h.meta_db("local-pg", DbEvent::Lost { error: DbError::Closed });
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart));
    h.key(KeyCode::Char('y'));
    assert_eq!(h.app.overlays.confirm().map(|c| c.action), Some(ConfirmAction::ExportStart), "still asked");
    assert!(export_sent(&mut h).is_none());
}

#[test]
fn a_new_metadata_session_while_the_key_is_read_exports_with_one_statement() {
    let dir = scratch("meta-new");
    let mut h = Harness::connected(Lang::En);
    table_tab(&mut h, 10);
    h.command(&format!("export {}", dir.join("a.csv").display()));
    assert!(h.sent().iter().any(|c| matches!(c, DbCommand::LoadStructure { .. })));
    // Lost and connected again between two looks: the key's answer will not come.
    let pid = h.app.tab().profile.unwrap();
    h.app.conns.next_generation(pid);
    h.app.handle_event(ratatui::crossterm::event::Event::FocusGained);
    let (_, _, guard, sink) = wait_export(&mut h);
    assert_eq!(guard, ExportGuard::Repeatable);
    drop(sink);
}

#[test]
fn csv_options_are_refused_for_the_other_formats() {
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 3, false);
    h.command("export json delim=; out.json");
    let err = h.cmdline().and_then(|c| c.error.clone()).map(|n| n.render(&h.app.i18n).to_string());
    assert!(err.as_deref().is_some_and(|e| e.starts_with("Those options are CSV's")), "{err:?}");
    h.key(KeyCode::Esc);
    h.command("export tsv quote=always out.tsv");
    assert!(h.cmdline().and_then(|c| c.error.clone()).is_some());
    h.key(KeyCode::Esc);
    // Even written as the default.
    h.command("export json delim=, out.json");
    assert!(h.cmdline().and_then(|c| c.error.clone()).is_some(), "an option given is refused");
}

/// An export in a tab whose manual-commit transaction is open reads there and leaves what the
/// transaction did as it was; the server ending the transaction during the export (its id) is
/// said with what was lost, once.
#[test]
fn an_export_leaves_the_open_manual_transaction_as_it_was() {
    use datarig_core::driver::{Outcome, ServerEnd};
    use datarig_core::policy::CommitRule;
    use datarig_i18n::Msg;
    let dir = scratch("manual-tx");
    let mut cfg = test_db_config();
    cfg.connections[0].policy = Some("stg".into());
    cfg.policies.insert("stg", Policy { commit: CommitRule::Manual, ..Policy::default() });
    let mut h = Harness::with_config(&cfg, Lang::En);
    h.db(DbEvent::Connected);
    // A write opens the transaction: 1 change, 3 rows.
    h.app.tab_mut().editor = Editor::new("UPDATE t SET x = 1 WHERE id < 4");
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    h.tab_db(0, DbEvent::Done { id, outcome: Outcome::Affected(3), elapsed: Duration::ZERO });
    h.tab_db(0, DbEvent::ManualBegun { id, index: 0 });
    h.tab_db(0, DbEvent::Block(true));
    h.tab_db(0, DbEvent::TxOpen(true));
    // A read in it, then every row of it exported.
    h.app.tab_mut().editor = Editor::new("SELECT * FROM t");
    first_page(&mut h, 100, true);
    let counts = |h: &Harness| h.app.tab().exec.tx.as_ref().map(|t| (t.changes, t.rows, t.log.len()));
    assert_eq!(counts(&h), Some((1, 3, 1)));
    h.sent();
    let path = dir.join("tx.csv");
    h.command(&format!("export {}", path.display()));
    let (eid, ..) = wait_export(&mut h);
    assert!(h.app.tab().exec.user_tx(), "the transaction stays open");
    h.tab_db(
        0,
        DbEvent::Exported { id: eid, result: Ok(ExportRead { rows: 0, last: None, complete: false }), cancelled: true },
    );
    pump_until(&mut h, "the end", done);
    assert_eq!(counts(&h), Some((1, 3, 1)), "the export changed nothing of the transaction's log");
    assert!(h.status(160, 45).contains("TX open · 1 change · 3 rows"), "{}", h.status(160, 45));
    // The server ends the transaction while another export reads (its id): said once, with
    // what was lost, nothing booked again.
    h.command(&format!("export {}", dir.join("tx2.csv").display()));
    if h.app.overlays.confirm().is_some() {
        h.keys("y");
    }
    let (eid, ..) = wait_export(&mut h);
    h.tab_db(0, DbEvent::TxClosedBy { id: eid, how: ServerEnd::RolledBack });
    h.tab_db(0, DbEvent::Block(false));
    h.tab_db(0, DbEvent::TxOpen(false));
    let notes: Vec<Msg> = h.app.tab().exec.run.notes.iter().map(|n| n.msg.clone()).collect();
    assert_eq!(notes.iter().filter(|m| **m == Msg::TxServerRolledBack { count: 1 }).count(), 1, "{notes:?}");
    assert!(!h.app.tab().exec.user_tx() && h.app.tab().exec.tx.is_none());
    h.tab_db(0, DbEvent::Exported { id: eid, result: Err(DbError::Server("deadlock".into())), cancelled: false });
    pump_until(&mut h, "the end", done);
}

/// A MySQL tab's first run opens its session, which says its time zone and character set as it
/// connects, before the statement runs: its result's text is exported as SQL, not refused as
/// read across a change of them.
#[test]
fn a_mysql_tabs_first_result_is_exported_as_sql() {
    use datarig_core::config::Config;
    use datarig_core::driver::keys::{KeyCatalog, KeyKind, NameRule};
    use datarig_core::driver::{ColumnOrigin, SessionValues, ValueKind};
    use datarig_core::profile::ConnectionConfig;
    let dir = scratch("mysql-first");
    let driver = FakeDriver::default();
    driver.mysql.store(true, std::sync::atomic::Ordering::SeqCst);
    let cfg = Config {
        connections: vec![ConnectionConfig { driver: "mysql".into(), ..ConnectionConfig::test_db() }],
        ..Config::default()
    };
    let mut h = Harness::with_driver(&cfg, Lang::En, driver);
    h.db(DbEvent::Connected);
    let mut k = KeyCatalog::default();
    k.set_names(NameRule::MySql { tables_ignore_case: false });
    k.set_server_zone("UTC");
    k.add_table(1, "shop", "users", [(1, "id".to_string()), (2, "email".to_string())]);
    k.mark(1, &[1], KeyKind::Primary);
    h.db(DbEvent::Keys(Ok(k)));
    let col = |name: &str, kind: ValueKind| {
        let origin = ColumnOrigin::Named { schema: "shop".into(), table: "users".into(), column: name.into() };
        ColumnMeta::new(name.into(), "varchar".into(), kind, Some(origin))
    };
    h.app.run(vec!["SELECT id, email FROM shop.users".to_string()]);
    h.db(DbEvent::SessionValues(SessionValues { time_zone: "SYSTEM".into(), charset: "utf8mb4".into() }));
    let id = h.app.tab().exec.query_id;
    let columns = vec![col("id", ValueKind::Integer), col("email", ValueKind::Text)];
    let rows = vec![vec![Some("1".into()), Some("a@x".into())]];
    h.db(DbEvent::Page { id, columns: Some(columns), rows, more: false, elapsed: Duration::ZERO });
    let path = dir.join("u.sql");
    h.command(&format!("export {}", path.display()));
    pump_until(&mut h, "the end", done);
    let flash = h.app.transient.as_ref().map(|(n, _)| n.render(&h.app.i18n).to_string()).unwrap_or_default();
    assert_eq!(
        std::fs::read_to_string(&path).ok().as_deref(),
        Some("INSERT INTO `shop`.`users` (`id`, `email`) VALUES (1, 'a@x');\n"),
        "{flash} {}",
        status(&h)
    );
}

/// A tab of a profile on `engine` (`postgres`, `mysql` or `mariadb`) that ran the query of table
/// `shop.users`, its session saying character set `charset` (`None`: it said nothing), with a
/// first page of its rows and more on the server; nothing sent since. The profile is `local-pg` or
/// `local-my`.
fn users_tab_on(engine: &str, charset: Option<&str>) -> Harness {
    use datarig_core::driver::{SessionValues, ValueKind};
    use datarig_core::sql::dialect::{Dialect, Language, MySqlMode};
    let family = engine != "postgres";
    let driver = FakeDriver::default();
    driver.mysql.store(family, std::sync::atomic::Ordering::SeqCst);
    let mut p = datarig_core::profile::ConnectionConfig::test_db();
    if family {
        (p.name, p.driver) = ("local-my".into(), "mysql".into());
    }
    let cfg = datarig_core::config::Config { connections: vec![p], ..Default::default() };
    let mut h = Harness::with_driver(&cfg, Lang::En, driver);
    let maria = Language::Sql(Dialect::MariaDb(MySqlMode::default()));
    if engine == "mariadb" {
        h.db(DbEvent::Language(maria));
    }
    h.db(DbEvent::Connected);
    let table = TableRef { schema: "shop".into(), name: "users".into() };
    let quote = if family { '`' } else { '"' };
    h.app.tab_mut().doc.table = Some(table);
    h.app.run(vec![format!("SELECT * FROM {quote}shop{quote}.{quote}users{quote}")]);
    if let Some(charset) = charset {
        let values = SessionValues { time_zone: "+00:00".into(), charset: charset.into() };
        h.db(DbEvent::SessionValues(values));
    }
    let kinds = [ValueKind::Integer, ValueKind::Text, ValueKind::Text, ValueKind::Text, ValueKind::Json];
    let columns: Vec<ColumnMeta> = ["id", "email", "name", "nickname", "profile"]
        .iter()
        .zip(kinds)
        .map(|(n, k)| ColumnMeta::new(n.to_string(), "text".into(), k, None))
        .collect();
    let row = |i: usize| vec![Some(i.to_string()), Some(format!("u{i}@x")), Some("n".into()), None, None];
    let id = h.app.tab().exec.query_id;
    let rows = (0..10).map(row).collect();
    // A MySQL session lets the statement go before the page, as when it keeps no rows open.
    if family {
        h.db(DbEvent::Released { id });
    }
    h.db(DbEvent::Page { id, columns: Some(columns), rows, more: true, elapsed: Duration::ZERO });
    h.sent();
    let want = match engine {
        "postgres" => EngineId::Postgres,
        "mysql" => EngineId::MySql,
        _ => EngineId::MariaDb,
    };
    let tab = h.app.tab().id;
    assert_eq!(h.app.tab_language(tab).engine(), want, "the tab's rules are {engine}'s");
    assert_eq!(h.app.tab().exec.prepared.language().engine(), want, "the tab's session is {engine}'s");
    h
}

/// `shop.users` keyed by its text column `email` alone.
fn users_keyed_by_email() -> datarig_core::driver::structure::TableStructure {
    let mut s = users_structure();
    s.primary_key = s.unique_constraints.first().cloned();
    s
}

/// Export tab `h`'s table, on profile `profile`, to CSV file `path`, its structure `s`: the
/// statement the export sends first and its guard; `None` when it asks first.
fn first_chunk(
    h: &mut Harness,
    profile: &str,
    path: &Path,
    s: datarig_core::driver::structure::TableStructure,
) -> Option<(String, ExportGuard, ExportSink)> {
    h.command(&format!("export {}", path.display()));
    h.meta_db(profile, DbEvent::Structure { schema: "shop".into(), table: "users".into(), result: Ok(Box::new(s)) });
    if h.overlay_kind().is_some() {
        return None;
    }
    let (_, sql, guard, sink) = wait_export(h);
    Some((sql, guard, sink))
}

/// The profile [`users_tab_on`] makes for `engine`.
fn profile_of(engine: &str) -> &'static str {
    if engine == "postgres" { "local-pg" } else { "local-my" }
}

/// A table keyed by a text column is read in chunks by it only where the session's text is read
/// whole: always on PostgreSQL, in a `utf8mb4` session only on MySQL and MariaDB (any other
/// character set, or none said, runs the table's own statement again as a whole, without a
/// question: the server is asked that it only reads).
#[test]
fn a_text_key_is_read_in_chunks_only_where_the_sessions_text_is_whole() {
    let dir = scratch("text-key");
    let pg = "SELECT * FROM \"shop\".\"users\" ORDER BY \"email\" LIMIT 10000";
    let family = "SELECT * FROM `shop`.`users` ORDER BY `email` LIMIT 10000";
    let plain = "SELECT * FROM `shop`.`users`";
    let cases = [
        ("postgres", None, Some(pg)),
        ("postgres", Some("latin1"), Some(pg)),
        ("mysql", Some("utf8mb4"), Some(family)),
        ("mysql", Some("latin1"), None),
        ("mysql", None, None),
        ("mariadb", Some("utf8mb4"), Some(family)),
        ("mariadb", Some("utf8mb3"), None),
        ("mariadb", None, None),
    ];
    for (i, (engine, charset, chunked)) in cases.into_iter().enumerate() {
        let mut h = users_tab_on(engine, charset);
        let path = dir.join(format!("users-{i}.csv"));
        let first = first_chunk(&mut h, profile_of(engine), &path, users_keyed_by_email());
        // Not by its key: the table's own statement runs again as a whole, guarded by the
        // server's answer that it only reads.
        let (sql, guard) = chunked.map_or((plain, ExportGuard::Repeatable), |sql| (sql, ExportGuard::Keyset));
        let (sent, sent_guard, _) = first.expect("an export of the table's own statement is not asked");
        assert_eq!((sent.as_str(), sent_guard), (sql, guard), "{engine} {charset:?}");
    }
}

/// An export whose session is lost says why by the engine: MySQL and MariaDB drop a connection
/// whose reader stays behind (`net_write_timeout`), PostgreSQL's session just ended.
#[test]
fn a_lost_session_says_why_by_the_engine() {
    let dir = scratch("lost-engine");
    let cases = [
        ("postgres", "the tab's session ended"),
        ("mysql", "the connection was lost while rows were written"),
        ("mariadb", "the connection was lost while rows were written"),
    ];
    for (engine, why) in cases {
        let mut h = users_tab_on(engine, Some("utf8mb4"));
        let path = dir.join(format!("lost-{engine}.csv"));
        let (_, guard, _sink) = first_chunk(&mut h, profile_of(engine), &path, users_structure()).expect("no question");
        assert_eq!(guard, ExportGuard::Keyset, "{engine}");
        let index = h.app.tabs.active_index();
        h.tab_db(index, DbEvent::Lost { error: DbError::Closed });
        pump_until(&mut h, "the end", done);
        let s = status(&h);
        assert!(s.starts_with("Export failed") && s.contains(why), "{engine}: {s}");
    }
}

/// `shop.items` as the MySQL driver reports its keys: `id` the primary key, `at` a `TIMESTAMP`,
/// `made` a `TIMESTAMP` the database generates, `dt` a `DATETIME`, `d` a `DOUBLE`.
fn items_keys() -> datarig_core::driver::keys::KeyCatalog {
    use datarig_core::driver::keys::{Generated, KeyCatalog, KeyKind, NameRule};
    let mut k = KeyCatalog::default();
    k.set_names(NameRule::MySql { tables_ignore_case: false });
    k.set_server_zone("UTC");
    let names = ["id", "at", "made", "dt", "d"];
    k.add_table(1, "shop", "items", names.iter().enumerate().map(|(i, n)| (i as i16 + 1, n.to_string())));
    k.mark(1, &[1], KeyKind::Primary);
    k.set_generated(1, 3, Generated::Expression);
    k
}

/// Column `name` of `shop.items` as the MySQL driver gives it (`items_keys`), of type `ty`.
fn item_column(name: &str, ty: &str) -> ColumnMeta {
    use datarig_core::driver::{ColumnOrigin, ValueKind};
    let kind = match ty {
        "int" => ValueKind::Integer,
        "timestamp" => ValueKind::TimestampTz,
        "datetime" => ValueKind::Timestamp,
        "double" | "float" => ValueKind::Float,
        other => panic!("no type {other}"),
    };
    let origin = ColumnOrigin::Named { schema: "shop".into(), table: "items".into(), column: name.into() };
    ColumnMeta::new(name.into(), ty.into(), kind, Some(origin))
}

/// The columns `cols` of `shop.items`, each of its own type.
fn item_columns(cols: &[&str]) -> Vec<ColumnMeta> {
    cols.iter()
        .map(|&c| {
            let ty = match c {
                "id" => "int",
                "at" | "made" => "timestamp",
                "dt" => "datetime",
                "f" => "float",
                _ => "double",
            };
            item_column(c, ty)
        })
        .collect()
}

/// Rows of text values (`None`: NULL).
fn text_rows(rows: &[&[Option<&str>]]) -> Vec<Vec<Option<String>>> {
    rows.iter().map(|r| r.iter().map(|v| v.map(str::to_string)).collect()).collect()
}

/// A tab of a MySQL profile (keys of `shop.items` read) that ran `SELECT <cols> FROM
/// shop.items`, its session at `+00:00` saying `said` before its first page `rows` came (`more`:
/// the server has more); nothing sent since.
fn items_tab(said: Vec<DbEvent>, cols: &[&str], rows: &[&[Option<&str>]], more: bool) -> Harness {
    items_tab_of(FakeDriver::default(), said, cols, rows, more)
}

/// [`items_tab`] on driver `driver`.
fn items_tab_of(
    driver: FakeDriver,
    said: Vec<DbEvent>,
    cols: &[&str],
    rows: &[&[Option<&str>]],
    more: bool,
) -> Harness {
    use datarig_core::driver::SessionValues;
    driver.mysql.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut p = datarig_core::profile::ConnectionConfig::test_db();
    (p.name, p.driver) = ("local-my".into(), "mysql".into());
    let mut pg = datarig_core::profile::ConnectionConfig::test_db();
    pg.name = "local-pg".into();
    let cfg = datarig_core::config::Config { connections: vec![p, pg], ..Default::default() };
    let mut h = Harness::with_driver(&cfg, Lang::En, driver);
    h.db(DbEvent::Connected);
    h.db(DbEvent::Keys(Ok(items_keys())));
    h.app.run(vec![format!("SELECT {} FROM shop.items", cols.join(", "))]);
    h.db(DbEvent::SessionValues(SessionValues { time_zone: "+00:00".into(), charset: "utf8mb4".into() }));
    for ev in said {
        h.db(ev);
    }
    let id = h.app.tab().exec.query_id;
    // A MySQL session lets the statement go before the page, as when it keeps no rows open.
    h.db(DbEvent::Released { id });
    h.db(DbEvent::Page { id, columns: Some(item_columns(cols)), rows: text_rows(rows), more, elapsed: Duration::ZERO });
    h.sent();
    h
}

/// Start the export `command` (`y` to its question, if it asks).
fn export_command(h: &mut Harness, command: &str) {
    h.command(command);
    if h.app.overlays.confirm().map(|c| c.action) == Some(ConfirmAction::ExportStart) {
        h.key(KeyCode::Char('y'));
    }
}

/// Export every row read again: the session sends `columns`, then `rows`, and answers.
fn export_again(h: &mut Harness, command: &str, columns: Vec<ColumnMeta>, rows: Vec<Vec<Option<String>>>) {
    export_command(h, command);
    let (id, _, _, sink) = wait_export(h);
    let n = rows.len() as u64;
    let feeder = std::thread::spawn(move || {
        let _ = sink.blocking_send(ExportBatch::Columns(columns));
        let _ = sink.blocking_send(ExportBatch::Rows(rows));
    });
    feeder.join().unwrap();
    // The writer may have stopped already (it then ignores the answer).
    let start = std::time::Instant::now();
    while !done(h) && start.elapsed() < Duration::from_secs(2) {
        h.app.pump_exports(Duration::from_millis(50));
    }
    if !done(h) {
        let index = h.app.tabs.active_index();
        let read = ExportRead { rows: n, last: None, complete: true };
        h.tab_db(index, DbEvent::Exported { id, result: Ok(read), cancelled: false });
    }
    pump_until(h, "the end", done);
}

const ENGINE_WORDS: &str = "This server does not read a time zone offset in a TIMESTAMP value (MariaDB, MySQL before \
                            8.0.19), so it cannot be copied or exported as SQL. Export as CSV or JSON still works.";
const NOT_YET_WORDS: &str = "The server version was not known yet when these rows were read, so a time with a time \
                             zone offset cannot be written safely as SQL.";
const UNKNOWN_WORDS: &str = "The server version is not known, so a time with a time zone offset cannot be written \
                             safely as SQL. Export as CSV or JSON still works, and so does copying from a session \
                             whose server version is known.";

/// An SQL file export writes a `TIMESTAMP` with its offset only where the server that read it
/// reads one: for MariaDB, MySQL 8.0.18 and a MySQL whose version is not known, an `INSERT` or an
/// `UPDATE` file of it fails with the reason, from the rows held and from every row read again
/// alike (a failure on its first row leaves no file; after rows were written, the partial file
/// keeps them); NULLs, zero dates and a generated `TIMESTAMP` left out of the `INSERT` are
/// exported as before. MySQL 8.4 writes it with its offset.
#[test]
fn a_timestamp_is_exported_as_sql_only_where_the_server_reads_its_offset() {
    let dir = scratch("x-offset");
    let at = Some("2024-10-27 00:30:00");
    let cols = ["id", "at", "made"];
    let servers = [("mariadb", ENGINE_WORDS), ("mysql-8.0.18", ENGINE_WORDS), ("mysql-unknown", UNKNOWN_WORDS)];
    let said = |server: &str| match server {
        "mariadb" => server_said(true, Some((11, 4, 13))),
        "mysql-8.0.18" => server_said(false, Some((8, 0, 18))),
        "mysql-unknown" => server_said(false, None),
        _ => mysql_8_4(),
    };
    for (server, words) in servers {
        for (format, scope) in [("", "fetched"), ("update ", "fetched"), ("", "all"), ("update ", "all")] {
            let case = format!("{server} {format}{scope}");
            // Its first row: nothing kept.
            let mut h = items_tab(said(server), &cols, &[&[Some("1"), at, at]], true);
            let path = dir.join(format!("first-{server}-{}{scope}.sql", format.trim()));
            let command = format!("export {format}{scope} {}", path.display());
            match scope {
                "fetched" => {
                    export_command(&mut h, &command);
                    pump_until(&mut h, "the end", done);
                }
                _ => export_again(&mut h, &command, item_columns(&cols), text_rows(&[&[Some("1"), at, at]])),
            }
            let s = status(&h);
            assert_eq!(s, format!("Export failed: column “at” is a TIMESTAMP. {words}"), "{case}");
            assert!(!path.exists() && !partial_of(&path).exists(), "{case}: no file");
            // A later row: the rows before it are in the partial file. A generated TIMESTAMP is
            // not in the INSERT, nor in the UPDATE's SET: not judged.
            let rows: &[&[Option<&str>]] = &[&[Some("1"), None, at], &[Some("2"), at, at]];
            let mut h = items_tab(said(server), &cols, rows, true);
            let path = dir.join(format!("later-{server}-{}{scope}.sql", format.trim()));
            let command = format!("export {format}{scope} {}", path.display());
            match scope {
                "fetched" => {
                    export_command(&mut h, &command);
                    pump_until(&mut h, "the end", done);
                }
                _ => export_again(&mut h, &command, item_columns(&cols), text_rows(rows)),
            }
            let s = status(&h);
            assert!(s.starts_with("Export failed after 1 row") && s.contains(words), "{case}: {s}");
            let kept = std::fs::read_to_string(partial_of(&path)).unwrap_or_default();
            assert_eq!(kept.lines().count(), 1, "{case}: {kept}");
            assert!(kept.contains("NULL") && !path.exists(), "{case}: {kept}");
        }
        // NULLs and zero dates: every row exported, as before.
        let rows: &[&[Option<&str>]] = &[&[Some("1"), None, at], &[Some("2"), Some("0000-00-00 00:00:00"), at]];
        let mut h = items_tab(said(server), &cols, rows, false);
        let path = dir.join(format!("null-{server}.sql"));
        export_command(&mut h, &format!("export {}", path.display()));
        pump_until(&mut h, "the end", done);
        assert_eq!(
            std::fs::read_to_string(&path).ok().as_deref(),
            Some(
                "INSERT INTO `shop`.`items` (`id`, `at`) VALUES (1, NULL);\n\
                 INSERT INTO `shop`.`items` (`id`, `at`) VALUES (2, '0000-00-00 00:00:00');\n"
            ),
            "{server}: {}",
            status(&h)
        );
    }
    // MySQL 8.4 reads the offset.
    for scope in ["fetched", "all"] {
        let mut h = items_tab(mysql_8_4(), &cols, &[&[Some("1"), at, at]], true);
        let path = dir.join(format!("mysql-8.4-{scope}.sql"));
        let command = format!("export {scope} {}", path.display());
        match scope {
            "fetched" => {
                export_command(&mut h, &command);
                pump_until(&mut h, "the end", done);
            }
            _ => export_again(&mut h, &command, item_columns(&cols), text_rows(&[&[Some("1"), at, at]])),
        }
        assert_eq!(
            std::fs::read_to_string(&path).ok().as_deref(),
            Some("INSERT INTO `shop`.`items` (`id`, `at`) VALUES (1, '2024-10-27 00:30:00+00:00');\n"),
            "{scope}: {}",
            status(&h)
        );
    }
}

/// What a MySQL 8.4 session says it is.
fn mysql_8_4() -> Vec<DbEvent> {
    server_said(false, Some((8, 4, 6)))
}

/// What the app flashed last, else the tab's status, as text.
fn told(h: &Harness) -> String {
    h.app.transient.as_ref().map_or_else(|| status(h), |(n, _)| n.render(&h.app.i18n).to_string())
}

/// The partial file of an export to `path`.
fn partial_of(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".partial");
    PathBuf::from(p)
}

/// The rows held keep what their session had said of its server when they were read: a MySQL 8.4
/// session that said it only after the first page leaves them refused, while every row read
/// again now is exported with the offset. A result from before the session was lost is not read
/// again (the session is not its own any more), as before.
#[test]
fn a_timestamp_held_and_read_again_is_judged_by_what_was_said_when_it_was_read() {
    let dir = scratch("x-late");
    let at = Some("2024-10-27 00:30:00");
    let cols = ["id", "at"];
    let mut h = items_tab(Vec::new(), &cols, &[&[Some("1"), at]], true);
    for ev in mysql_8_4() {
        h.db(ev);
    }
    let held = dir.join("held.sql");
    export_command(&mut h, &format!("export fetched {}", held.display()));
    pump_until(&mut h, "the end", done);
    let s = status(&h);
    assert!(s.starts_with("Export failed") && s.contains(NOT_YET_WORDS), "{s}");
    let again = dir.join("again.sql");
    export_again(
        &mut h,
        &format!("export all {}", again.display()),
        item_columns(&cols),
        text_rows(&[&[Some("1"), at], &[Some("2"), at]]),
    );
    assert_eq!(
        std::fs::read_to_string(&again).ok().as_deref(),
        Some(
            "INSERT INTO `shop`.`items` (`id`, `at`) VALUES (1, '2024-10-27 00:30:00+00:00');\n\
             INSERT INTO `shop`.`items` (`id`, `at`) VALUES (2, '2024-10-27 00:30:00+00:00');\n"
        ),
        "{}",
        status(&h)
    );
    // The session is lost, then connects again: its old result is not read again.
    let index = h.app.tabs.active_index();
    h.tab_db(index, DbEvent::Lost { error: DbError::Closed });
    let values = datarig_core::driver::SessionValues { time_zone: "+00:00".into(), charset: "utf8mb4".into() };
    let mut said = mysql_8_4();
    said.push(DbEvent::SessionValues(values));
    reconnect_keeping_the_result(&mut h, index, "SELECT * FROM shop.gone", said);
    let facts = h.app.tab().exec.current_facts().cloned().expect("facts");
    assert_eq!(facts.version, datarig_core::engine::Fact::Known(datarig_core::engine::Version::new(8, 4, 6)));
    let stale = dir.join("stale.sql");
    // The failed run's messages are shown: back to the rows read before.
    h.app.focus = datarig_tui::app::Focus::Results;
    h.keys("HH");
    assert!(h.screen(120, 30).contains("[Result 1]"), "{}", h.screen(120, 30));
    h.app.transient = None;
    h.command(&format!("export all {}", stale.display()));
    assert_eq!(told(&h), h.app.i18n.label(datarig_i18n::Label::ExportStale).to_string());
    assert!(export_sent(&mut h).is_none() && !stale.exists());
}

/// Rows held are written as SQL by the rules of the engine that read them: once their tab is on
/// a PostgreSQL profile, an SQL export of them is refused (read on another engine). Every row read
/// again is written in the tab's dialect, as before: not refused as read on another engine, but
/// as a result that is not of the tab's session.
#[test]
fn an_sql_export_of_rows_read_on_another_engine_is_refused() {
    let dir = scratch("x-elsewhere");
    let driver = FakeDriver::default();
    let mysql = driver.mysql.clone();
    let mut h = items_tab_of(driver, mysql_8_4(), &["id"], &[&[Some("1")]], true);
    let tab = h.app.tab().id;
    // The fake driver serves PostgreSQL's profile as PostgreSQL from now on.
    mysql.store(false, std::sync::atomic::Ordering::SeqCst);
    h.command("conn local-pg");
    h.db(DbEvent::Connected);
    h.command("conn local-my");
    assert_eq!(h.app.tab().id, tab);
    h.keys(" cs");
    if h.overlay_kind() == Some(OverlayKind::Confirm) {
        h.keys("y");
    }
    h.type_text("local-pg");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.tab_language(tab).engine(), EngineId::Postgres);
    let held = dir.join("held.sql");
    h.app.transient = None;
    h.command(&format!("export fetched {}", held.display()));
    let flash = h.app.transient.as_ref().map(|(n, _)| n.render(&h.app.i18n).to_string()).unwrap_or_default();
    assert_eq!(
        flash,
        "Not exported as SQL: these rows were read on another database engine than the one the tab uses now; run the \
         query again"
    );
    assert!(!held.exists());
    // The export dialog strikes SQL INSERT and UPDATE with the same reason.
    h.app.focus = datarig_tui::app::Focus::Results;
    h.keys(" re");
    assert_eq!(h.overlay_kind(), Some(OverlayKind::Export), "the dialog opened");
    use datarig_tui::app::export_form::ExportField;
    let tab_to = |h: &mut Harness, field: ExportField| {
        for _ in 0..12 {
            if h.app.overlays.export_form().expect("the dialog").focus == field {
                return;
            }
            h.key(KeyCode::Tab);
        }
        panic!("no field {field:?}");
    };
    // The rows held (every row read again is written in the tab's dialect).
    tab_to(&mut h, ExportField::Scope);
    h.key(KeyCode::Right);
    assert_eq!(h.app.overlays.export_form().unwrap().scope, datarig_tui::app::export::ExportScope::Fetched);
    tab_to(&mut h, ExportField::Format);
    h.key(KeyCode::Enter);
    let screen = h.screen(240, 45);
    let reason = "these rows were read on another database engine";
    for format in ["SQL INSERT", "SQL UPDATE"] {
        assert!(screen.lines().any(|l| l.contains(format) && l.contains(reason)), "{format}: {screen}");
    }
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert_eq!(h.overlay_kind(), None);
    // As CSV they are still exported.
    let csv = dir.join("held.csv");
    h.command(&format!("export fetched {}", csv.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(std::fs::read_to_string(&csv).ok().as_deref(), Some("id\n1\n"), "{}", status(&h));
    let again = dir.join("again.sql");
    h.app.transient = None;
    h.command(&format!("export all {}", again.display()));
    assert!(!told(&h).contains("another database engine"), "{}", told(&h));
    let again_csv = dir.join("again.csv");
    h.app.transient = None;
    h.command(&format!("export all {}", again_csv.display()));
    assert_eq!(told(&h), h.app.i18n.label(datarig_i18n::Label::ExportStale).to_string());
    assert!(export_sent(&mut h).is_none() && !again.exists() && !again_csv.exists());
}

/// Every row read again for an SQL file is written by the types its values were judged by: a
/// column of the same name whose type changed (a `DATETIME` that is now a `TIMESTAMP`, a `DOUBLE`
/// that is now a `FLOAT`, of the same kind) stops the export, as other columns would. A CSV or a
/// JSON file of the same rows is written as before.
#[test]
fn a_column_whose_type_changed_stops_an_sql_export() {
    let dir = scratch("x-types");
    let cols = ["id", "dt", "d"];
    let rows = || text_rows(&[&[Some("1"), Some("2024-10-27 00:30:00"), Some("0.5")]]);
    let changed = [
        ("kind", vec![item_column("id", "int"), item_column("dt", "timestamp"), item_column("d", "double")]),
        ("type", vec![item_column("id", "int"), item_column("dt", "datetime"), item_column("d", "float")]),
    ];
    let row: &[&[Option<&str>]] = &[&[Some("1"), Some("2024-10-27 00:30:00"), Some("0.5")]];
    for (what, columns) in changed {
        let mut h = items_tab(mysql_8_4(), &cols, row, true);
        let path = dir.join(format!("{what}.sql"));
        export_again(&mut h, &format!("export all {}", path.display()), columns.clone(), rows());
        let s = status(&h);
        assert!(s.contains("the result's columns changed while it was read"), "{what}: {s}");
        assert!(!path.exists(), "{what}");
        for ext in ["csv", "json"] {
            let mut h = items_tab(mysql_8_4(), &cols, row, true);
            let path = dir.join(format!("{what}.{ext}"));
            export_again(&mut h, &format!("export all {}", path.display()), columns.clone(), rows());
            assert!(path.exists(), "{what}.{ext}: {}", status(&h));
        }
    }
}

/// The same check on the rows a session still had in the channel when it answered: with the
/// answer in before any batch, the writer reads every batch after it, a column whose type
/// changed among them.
#[test]
fn a_column_whose_type_changed_stops_an_sql_export_on_its_last_rows() {
    let dir = scratch("x-types-last");
    let cols = ["id", "dt"];
    let row = |id: &str| vec![Some(id.to_string()), Some("2024-10-27 00:30:00".to_string())];
    let mut h = items_tab(mysql_8_4(), &cols, &[&[Some("1"), Some("2024-10-27 00:30:00")]], true);
    let path = dir.join("last.sql");
    export_command(&mut h, &format!("export all {}", path.display()));
    let (id, _, _, sink) = wait_export(&mut h);
    let index = h.app.tabs.active_index();
    let read = ExportRead { rows: 2, last: None, complete: true };
    h.tab_db(index, DbEvent::Exported { id, result: Ok(read), cancelled: false });
    let changed = vec![item_column("id", "int"), item_column("dt", "timestamp")];
    let feeder = std::thread::spawn(move || {
        let _ = sink.blocking_send(ExportBatch::Rows(vec![row("1")]));
        let _ = sink.blocking_send(ExportBatch::Columns(changed));
        let _ = sink.blocking_send(ExportBatch::Rows(vec![row("2")]));
    });
    pump_until(&mut h, "the end", done);
    feeder.join().unwrap();
    let s = status(&h);
    assert!(s.contains("the result's columns changed while it was read"), "{s}");
    assert!(!path.exists());
}

/// A CSV file of every row read again takes the rows a session still had in the channel when it
/// answered as they come, a columns batch among them changing nothing: only an SQL file judges
/// its values by the columns' types there.
#[test]
fn a_csv_export_takes_its_last_rows_whatever_columns_come_with_them() {
    let dir = scratch("csv-last");
    let mut h = Harness::connected(Lang::En);
    first_page(&mut h, 10, true);
    h.sent();
    let path = dir.join("last.csv");
    h.command(&format!("export all {}", path.display()));
    let (id, _, _, sink) = wait_export(&mut h);
    h.tab_db(
        0,
        DbEvent::Exported { id, result: Ok(ExportRead { rows: 5, last: None, complete: true }), cancelled: false },
    );
    let feeder = std::thread::spawn(move || {
        let _ = sink.blocking_send(ExportBatch::Rows(rows(0, 2)));
        let _ = sink.blocking_send(ExportBatch::Columns(vec![meta("other", "text", false, false)]));
        let _ = sink.blocking_send(ExportBatch::Rows(rows(2, 3)));
    });
    pump_until(&mut h, "the end", done);
    feeder.join().unwrap();
    assert!(status(&h).starts_with("Exported 5 rows to "), "{}", status(&h));
    // Every row in order, the header of the result's own columns: row 0's NULL name empty, the
    // names quoted (a comma and quotes in them, the quotes doubled).
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "id,name\n\
         0,\n\
         1,\"n\u{d55c}1, \"\"q\"\"\"\n\
         2,\"n\u{d55c}2, \"\"q\"\"\"\n\
         3,\"n\u{d55c}3, \"\"q\"\"\"\n\
         4,\"n\u{d55c}4, \"\"q\"\"\"\n"
    );
}

/// A result whose `zh` column is read whole only while all ASCII (a SQL Server `varchar` in a
/// code page whose table the app does not know to agree with the server's), its rows `rows`;
/// the grid focused, nothing sent since.
fn code_page_result(h: &mut Harness, rows: &[(&str, &str)]) {
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let index = h.app.tabs.active_index();
    let zh = ColumnMeta { ascii_whole_only: true, ..meta("zh", "text", false, false) };
    let columns = vec![meta("id", "int8", true, false), zh];
    let rows = rows.iter().map(|(id, v)| vec![Some(id.to_string()), Some(v.to_string())]).collect();
    h.tab_db(index, DbEvent::Page { id, columns: Some(columns), rows, more: false, elapsed: Duration::ZERO });
    h.sent();
}

/// A value its code page does not let be read whole (`€` decoded from bytes the server holds
/// as another character) is copied in no text format: a TSV copy (of the rows and of the one
/// cell), a CSV and a JSON copy refuse it with the reason a copy as SQL gives, and nothing is
/// copied. The same rows all in ASCII are copied as before.
#[test]
fn a_value_its_code_page_does_not_read_whole_is_not_copied_as_text() {
    let mut h = Harness::connected(Lang::En);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    code_page_result(&mut h, &[("1", "\u{20ac}"), ("2", "abc")]);
    let copies = || clip.texts.lock().unwrap().len();
    let reason = "column “zh” has a value that is not shown whole";
    for format in ["tsv", "csv", "json"] {
        let before = copies();
        h.command(&format!("copy {format} all"));
        let s = told(&h);
        assert!(s.contains(&format!("Not copied: {reason}")), "{format}: {s}");
        assert_eq!(copies(), before, "{format}: nothing copied");
    }
    // The cell itself (`y` on it copies its value as TSV).
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, datarig_tui::app::Focus::Results);
    h.keys("l");
    let before = copies();
    h.keys("y");
    assert!(told(&h).contains(&format!("Not copied: {reason}")), "{}", told(&h));
    assert_eq!(copies(), before, "the cell: nothing copied");
    // All in ASCII: as before.
    code_page_result(&mut h, &[("1", "x"), ("2", "abc")]);
    h.command("copy tsv all");
    assert_eq!(clip.last().as_deref(), Some("1\tx\n2\tabc"));
}

/// A value its code page does not let be read whole is exported in no text format: a JSON and a
/// CSV export fail on it with the reason an SQL export gives, and no file holds it. The same
/// rows all in ASCII are exported as before.
#[test]
fn a_value_its_code_page_does_not_read_whole_is_not_exported_as_text() {
    let dir = scratch("code-page");
    let mut h = Harness::connected(Lang::En);
    code_page_result(&mut h, &[("1", "\u{20ac}"), ("2", "abc")]);
    let reason = "column “zh” has a value that is not shown whole";
    for ext in ["json", "csv"] {
        let path = dir.join(format!("zh.{ext}"));
        h.command(&format!("export fetched {}", path.display()));
        pump_until(&mut h, "the end", done);
        let s = status(&h);
        assert!(s.contains(reason), "{ext}: {s}");
        assert!(!path.exists(), "{ext}: nothing written");
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            let text = std::fs::read_to_string(f.path()).unwrap_or_default();
            assert!(!text.contains('\u{20ac}'), "{ext}: {} holds the character", f.path().display());
        }
    }
    // All in ASCII: as before.
    code_page_result(&mut h, &[("1", "x"), ("2", "abc")]);
    let path = dir.join("ascii.json");
    h.command(&format!("export fetched {}", path.display()));
    pump_until(&mut h, "the end", done);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}: {}", status(&h)));
    assert!(text.contains("\"abc\""), "{text}");
}

/// A result whose `ko` column may hold a value the driver could not decode (a SQL Server
/// `varchar` of code page 949, whose characters are copied), its rows `rows`; nothing sent
/// since.
fn undecoded_result(h: &mut Harness, rows: &[(&str, &str)]) {
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let index = h.app.tabs.active_index();
    let ko = ColumnMeta { undecodable: true, ..meta("ko", "text", false, false) };
    let columns = vec![meta("id", "int8", true, false), ko];
    let rows = rows.iter().map(|(id, v)| vec![Some(id.to_string()), Some(v.to_string())]).collect();
    h.tab_db(index, DbEvent::Page { id, columns: Some(columns), rows, more: false, elapsed: Duration::ZERO });
    h.sent();
}

/// A value the driver could not decode (U+FFFD and its bytes) is drawn in the look of NULL, not
/// as text, and the cell viewer says it in words; the decoded values beside it are drawn as text.
/// No copy takes it: a TSV, CSV and JSON copy, an SQL `IN` copy and `y` on the cell refuse it,
/// and so do a CSV and a JSON export, with the reason; nothing is copied or written. The decoded
/// values alone are copied as before.
#[test]
fn a_value_not_decoded_is_marked_and_never_copied_or_exported() {
    use datarig_tui::theme;
    use datarig_tui::widgets::grid::viewer_text_of;
    use ratatui::style::Modifier;
    let dir = scratch("not-decoded");
    let mut h = Harness::connected(Lang::En);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    let th = theme::DARK;
    h.app.theme = std::sync::Arc::new(th.clone());
    undecoded_result(&mut h, &[("1", "\u{ac00}"), ("2", "\u{FFFD}0xC9A1"), ("3", "0xC9A1")]);
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, datarig_tui::app::Focus::Results);
    let t = h.draw(80, 24);
    let buf = t.backend().buffer();
    let g = &h.app.tab().grid;
    let look = |row: usize| {
        let r = g.cell_rect(row, 1, 3).expect("on screen");
        let text: String = (r.x + 1..r.x + r.width).map(|x| buf[(x, r.y)].symbol().to_string()).collect();
        (text.trim_end().to_string(), buf[(r.x + 1, r.y)].fg, buf[(r.x + 1, r.y)].modifier.contains(Modifier::ITALIC))
    };
    assert_eq!(look(1), ("\u{FFFD}0xC9A1".to_string(), th.null_fg, true), "a marker, as NULL is");
    assert_eq!(look(0), ("\u{ac00}".to_string(), th.fg, false), "decoded: text");
    assert_eq!(look(2), ("0xC9A1".to_string(), th.fg, false), "text that spells bytes: text");
    let datarig_tui::app::Results::Rows(rs) = &h.app.tab().results else { panic!("rows") };
    let viewed = |row| viewer_text_of(rs, row, 1, &h.app.i18n).expect("a cell").1;
    assert_eq!(viewed(1), "(not decoded from its code page) 0xC9A1");
    assert_eq!(viewed(2), "0xC9A1");
    let copies = || clip.texts.lock().unwrap().len();
    let reason = "column “ko” has a value its code page could not decode (shown as its bytes)";
    for format in ["tsv", "csv", "json"] {
        let before = copies();
        h.command(&format!("copy {format} all"));
        let s = told(&h);
        assert!(s.contains(&format!("Not copied: {reason}")), "{format}: {s}");
        assert_eq!(copies(), before, "{format}: nothing copied");
    }
    // As SQL: an `IN` list of the column's cells.
    h.keys("gg0lvjj");
    let before = copies();
    h.command("copy in selection");
    assert!(told(&h).contains(&format!("Not copied as SQL: {reason}")), "{}", told(&h));
    assert_eq!(copies(), before, "in: nothing copied");
    // The cell itself.
    h.key(KeyCode::Esc);
    h.keys("ggjl");
    h.keys("y");
    assert!(told(&h).contains(&format!("Not copied: {reason}")), "{}", told(&h));
    assert_eq!(copies(), before, "the cell: nothing copied");
    for ext in ["json", "csv"] {
        let path = dir.join(format!("ko.{ext}"));
        h.command(&format!("export fetched {}", path.display()));
        pump_until(&mut h, "the end", done);
        let s = status(&h);
        assert!(s.contains(reason), "{ext}: {s}");
        assert!(!path.exists(), "{ext}: nothing written");
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            let text = std::fs::read_to_string(f.path()).unwrap_or_default();
            assert!(!text.contains("C9A1"), "{ext}: {} holds the bytes", f.path().display());
        }
    }
    // The decoded values, text that spells bytes among them: as before.
    undecoded_result(&mut h, &[("1", "\u{ac00}"), ("3", "0xC9A1")]);
    h.command("copy tsv all");
    assert_eq!(clip.last().as_deref(), Some("1\t\u{ac00}\n3\t0xC9A1"));
}

/// A result whose `nv` column's values may have come cut (a SQL Server `nvarchar(max)` read
/// under a limited `TEXTSIZE`), its rows `rows`; nothing sent since.
fn cut_result(h: &mut Harness, rows: &[(&str, Option<&str>)]) {
    h.ctrl('e');
    let id = h.app.tab().exec.query_id;
    let index = h.app.tabs.active_index();
    let nv = ColumnMeta { may_be_cut: true, ..meta("nv", "text", false, false) };
    let columns = vec![meta("id", "int8", true, false), nv];
    let rows = rows.iter().map(|(id, v)| vec![Some(id.to_string()), v.map(str::to_string)]).collect();
    h.tab_db(index, DbEvent::Page { id, columns: Some(columns), rows, more: false, elapsed: Duration::ZERO });
    h.sent();
}

/// A value that may have come cut is shown as it came, but no copy takes it: a TSV, CSV and
/// JSON copy, an SQL `IN` copy of its column and `y` on the cell refuse it, and so do a CSV and an SQL
/// export, with the reason; nothing is copied or written. NULL in such a column, and the other
/// columns, are copied as before.
#[test]
fn a_value_that_may_have_come_cut_is_never_copied_or_exported() {
    let dir = scratch("may-be-cut");
    let mut h = Harness::connected(Lang::En);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    cut_result(&mut h, &[("1", Some("01234")), ("2", None)]);
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, datarig_tui::app::Focus::Results);
    let copies = || clip.texts.lock().unwrap().len();
    let reason = "column “nv” may have values cut short by this session's TEXTSIZE";
    for format in ["tsv", "csv", "json"] {
        let before = copies();
        h.command(&format!("copy {format} all"));
        let s = told(&h);
        assert!(s.contains(&format!("Not copied: {reason}")), "{format}: {s}");
        assert_eq!(copies(), before, "{format}: nothing copied");
    }
    // As SQL: an `IN` list of the column's cells.
    h.keys("gg0lvj");
    let before = copies();
    h.command("copy in selection");
    assert!(told(&h).contains(&format!("Not copied as SQL: {reason}")), "{}", told(&h));
    assert_eq!(copies(), before, "in: nothing copied");
    h.key(KeyCode::Esc);
    h.keys("ggl");
    let before = copies();
    h.keys("y");
    assert!(told(&h).contains(&format!("Not copied: {reason}")), "{}", told(&h));
    assert_eq!(copies(), before, "the cell: nothing copied");
    for ext in ["csv", "sql"] {
        let path = dir.join(format!("nv.{ext}"));
        h.command(&format!("export fetched {}", path.display()));
        pump_until(&mut h, "the end", done);
        let s = status(&h);
        assert!(s.contains(reason), "{ext}: {s}");
        assert!(!path.exists(), "{ext}: nothing written");
    }
    // NULL and the other columns: as before.
    cut_result(&mut h, &[("2", None)]);
    h.command("copy csv all");
    assert_eq!(clip.last().as_deref(), Some("id,nv\n2,"), "{}", told(&h));
}

/// A MySQL `FLOAT` is not copied as SQL (its server sends it rounded), but the text formats
/// write it as shown, as before: a TSV and a CSV copy and a CSV and a JSON export carry it.
#[test]
fn a_mysql_float_is_still_written_as_shown_in_the_text_formats() {
    let dir = scratch("float");
    let mut h =
        items_tab(mysql_8_4(), &["id", "f"], &[&[Some("1"), Some("0.1")], &[Some("2"), Some("16777200")]], false);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    h.command("copy tsv all");
    assert_eq!(clip.last().as_deref(), Some("1\t0.1\n2\t16777200"), "{}", told(&h));
    h.command("copy csv all");
    assert_eq!(clip.last().as_deref(), Some("id,f\n1,0.1\n2,16777200"), "{}", told(&h));
    let path = dir.join("f.csv");
    h.command(&format!("export fetched {}", path.display()));
    pump_until(&mut h, "the end", done);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}: {}", status(&h))),
        "id,f\n1,0.1\n2,16777200\n"
    );
    let path = dir.join("f.json");
    h.command(&format!("export fetched {}", path.display()));
    pump_until(&mut h, "the end", done);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}: {}", status(&h)));
    assert!(text.contains("0.1") && text.contains("16777200"), "{text}");
}

/// `dbo.items` as the SQL Server driver reports its keys: `id` the primary key.
fn mssql_items_keys() -> datarig_core::driver::keys::KeyCatalog {
    use datarig_core::driver::keys::{KeyCatalog, KeyKind};
    let mut k = KeyCatalog::default();
    let names = ["id", "dt", "sdt", "dt2", "dto", "v", "d", "t"];
    k.add_table(1, "dbo", "items", names.iter().enumerate().map(|(i, n)| (i as i16 + 1, n.to_string())));
    k.mark(1, &[1], KeyKind::Primary);
    k
}

/// The columns `cols` of `dbo.items` as the SQL Server driver gives them: `id` an `int`, `dt` a
/// `datetime`, `sdt` a `smalldatetime`, `dt2` a `datetime2`, `dto` a `datetimeoffset`, `v` a
/// `sql_variant`, `d` a `date` and `t` a `time`.
fn mssql_item_columns(cols: &[&str]) -> Vec<ColumnMeta> {
    use datarig_core::driver::{ColumnOrigin, ValueKind as V};
    cols.iter()
        .map(|&name| {
            let (ty, kind) = match name {
                "id" => ("int", V::Integer),
                "dt" => ("datetime", V::Timestamp),
                "sdt" => ("smalldatetime", V::Timestamp),
                "dt2" => ("datetime2", V::Timestamp),
                "dto" => ("datetimeoffset", V::TimestampTz),
                "v" => ("sql_variant", V::Other),
                "d" => ("date", V::Date),
                "t" => ("time", V::Time),
                other => panic!("no column {other}"),
            };
            let origin = ColumnOrigin::Named { schema: "dbo".into(), table: "items".into(), column: name.into() };
            ColumnMeta::new(name.into(), ty.into(), kind, Some(origin))
        })
        .collect()
}

/// A tab of a SQL Server profile (keys of `dbo.items` read) that ran `SELECT <cols> FROM
/// dbo.items` and got its first page `rows` (`more`: the server has more); nothing sent since.
fn mssql_items_tab(cols: &[&str], rows: &[&[Option<&str>]], more: bool) -> Harness {
    let mut p = datarig_core::profile::ConnectionConfig::test_db();
    (p.name, p.driver) = ("local-ms".into(), "sqlserver".into());
    let cfg = datarig_core::config::Config { connections: vec![p], ..Default::default() };
    let mut h = Harness::with_driver(&cfg, Lang::En, FakeDriver::default());
    h.db(DbEvent::Connected);
    h.db(DbEvent::Keys(Ok(mssql_items_keys())));
    h.app.run(vec![format!("SELECT {} FROM dbo.items", cols.join(", "))]);
    let id = h.app.tab().exec.query_id;
    let columns = Some(mssql_item_columns(cols));
    h.db(DbEvent::Page { id, columns, rows: text_rows(rows), more, elapsed: Duration::ZERO });
    h.sent();
    h
}

/// Export `rows` of the SQL Server tab `h` to `path` as `scope` says: the rows held
/// (`fetched`), or every row read again (`all`, the session sends `rows` again).
fn mssql_export(h: &mut Harness, scope: &str, path: &Path, cols: &[&str], rows: &[&[Option<&str>]]) {
    let command = format!("export {scope} {}", path.display());
    match scope {
        "fetched" => {
            export_command(h, &command);
            pump_until(h, "the end", done);
        }
        _ => export_again(h, &command, mssql_item_columns(cols), text_rows(rows)),
    }
}

/// SQL Server reads a `datetime` or a `smalldatetime` written `2026-01-02 10:00:00` by the
/// session's `DATEFORMAT` (1 February under `SET LANGUAGE British`, and the 13th is no date):
/// Copy as SQL (`INSERT`, `UPDATE`, `IN`) and the SQL export (the rows held and every row read
/// again) write every date and time with a `T`, which every setting reads alike. A `sql_variant`
/// is shown as the value it holds and would be written as text: a value of it is refused, naming
/// its column (the export keeps the rows before it in its partial file), a NULL of it is written,
/// and `y` copies its text but keeps no cells of it for `g p`.
#[test]
fn sql_server_dates_are_written_with_a_t_and_a_sql_variant_is_refused() {
    let dir = scratch("mssql-literals");
    let cols = ["id", "dt", "sdt", "dt2", "dto", "v"];
    let dates: &[Option<&str>] = &[
        Some("1"),
        Some("2026-01-02 10:00:00.000"),
        Some("2026-01-13 23:59:00"),
        Some("2026-01-02 10:00:00.1234567"),
        Some("2026-01-02 10:00:00.1234567+05:30"),
        None,
    ];
    let variant: &[Option<&str>] = &[Some("2"), None, None, None, None, Some("5")];
    let insert = "INSERT INTO [dbo].[items] ([id], [dt], [sdt], [dt2], [dto], [v]) VALUES (1, \
                  N'2026-01-02T10:00:00.000', N'2026-01-13T23:59:00', N'2026-01-02T10:00:00.1234567', \
                  N'2026-01-02T10:00:00.1234567+05:30', NULL);";
    let mut h = mssql_items_tab(&cols, &[dates], false);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    h.command("copy insert all");
    assert_eq!(clip.last().as_deref(), Some(insert), "{}", told(&h));
    h.command("copy update all");
    let update = clip.last().unwrap_or_default();
    let t_form = ["N'2026-01-02T10:00:00.000'", "N'2026-01-13T23:59:00'", "N'2026-01-02T10:00:00.1234567+05:30'"];
    assert!(update.starts_with("UPDATE [dbo].[items] SET "), "{update} ({})", told(&h));
    assert!(t_form.iter().all(|v| update.contains(v)) && update.ends_with("WHERE [id] = 1;"), "{update}");
    let mut one =
        mssql_items_tab(&["dt"], &[&[Some("2026-01-02 10:00:00.000")], &[Some("2026-01-13 23:59:59.997")]], false);
    let listed = FakeClipboard::attach(&mut one, false, &[]);
    one.command("copy in all");
    assert_eq!(
        listed.last().as_deref(),
        Some("(N'2026-01-02T10:00:00.000', N'2026-01-13T23:59:59.997')"),
        "{}",
        told(&one)
    );
    for scope in ["fetched", "all"] {
        let mut h = mssql_items_tab(&cols, &[dates], scope == "all");
        let path = dir.join(format!("dates-{scope}.sql"));
        mssql_export(&mut h, scope, &path, &cols, &[dates]);
        let written = std::fs::read_to_string(&path).ok();
        assert_eq!(written.as_deref(), Some(format!("{insert}\n").as_str()), "{scope}: {}", status(&h));
    }

    // A value of a `sql_variant`.
    let reason = "column “v” is a sql_variant, whose values would be written as text, not as the types they hold";
    let mut h = mssql_items_tab(&cols, &[dates, variant], false);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    let copies = || clip.texts.lock().unwrap().len();
    for format in ["insert", "update"] {
        let before = copies();
        h.command(&format!("copy {format} all"));
        assert!(told(&h).contains(&format!("Not copied as SQL: {reason}")), "{format}: {}", told(&h));
        assert_eq!(copies(), before, "{format}: nothing copied");
    }
    let mut one = mssql_items_tab(&["v"], &[&[Some("5")], &[None]], false);
    let listed = FakeClipboard::attach(&mut one, false, &[]);
    one.command("copy in all");
    assert!(told(&one).contains(&format!("Not copied as SQL: {reason}")), "{}", told(&one));
    assert_eq!(listed.last(), None, "in: nothing copied");
    for scope in ["fetched", "all"] {
        let rows = [dates, variant];
        let mut h = mssql_items_tab(&cols, &rows, scope == "all");
        let path = dir.join(format!("variant-{scope}.sql"));
        mssql_export(&mut h, scope, &path, &cols, &rows);
        let s = status(&h);
        assert!(s.starts_with("Export failed after 1 row") && s.contains(reason), "{scope}: {s}");
        assert!(!path.exists(), "{scope}: no file");
        let kept = std::fs::read_to_string(partial_of(&path)).ok();
        assert_eq!(kept.as_deref(), Some(format!("{insert}\n").as_str()), "{scope}: the rows before it");
    }
    // Its NULL: written as NULL (the first row above); `y` on a value: its text is copied, and no
    // cells are kept for `g p`.
    h.app.focus = datarig_tui::app::Focus::Results;
    h.keys("ggj$");
    let before = copies();
    h.keys("y");
    assert_eq!((copies(), clip.last().as_deref()), (before + 1, Some("5")), "{}", told(&h));
    let kept = told(&h);
    assert!(kept.starts_with("Not kept for") && kept.contains(reason), "{kept}");
}

/// A SQL Server `date` is written as a typed literal, `CAST(N'2026-01-02' AS date)`, which every
/// language and `DATEFORMAT` reads the same, also when the copy goes into a `datetime` column of
/// another table (`N'2026-01-02'` there is 1 February under `SET LANGUAGE British`, and the 13th
/// no date at all): Copy as SQL (`INSERT`, `UPDATE`, `IN`) and the SQL export (the rows held and
/// every row read again). NULL stays `NULL`, and a time alone, which has no day and month to
/// read, stays text.
#[test]
fn a_sql_server_date_is_written_as_a_typed_literal() {
    let dir = scratch("mssql-date-literals");
    let cols = ["id", "d", "t"];
    let rows: &[&[Option<&str>]] =
        &[&[Some("1"), Some("2026-01-02"), Some("10:00:00.1234567")], &[Some("2"), None, None]];
    let insert = "INSERT INTO [dbo].[items] ([id], [d], [t]) VALUES (1, CAST(N'2026-01-02' AS date), \
                  N'10:00:00.1234567');\nINSERT INTO [dbo].[items] ([id], [d], [t]) VALUES (2, NULL, NULL);";
    let mut h = mssql_items_tab(&cols, rows, false);
    let clip = FakeClipboard::attach(&mut h, false, &[]);
    h.command("copy insert all");
    assert_eq!(clip.last().as_deref(), Some(insert), "{}", told(&h));
    h.command("copy update all");
    let update = "UPDATE [dbo].[items] SET [d] = CAST(N'2026-01-02' AS date), [t] = N'10:00:00.1234567' \
                  WHERE [id] = 1;\nUPDATE [dbo].[items] SET [d] = NULL, [t] = NULL WHERE [id] = 2;";
    assert_eq!(clip.last().as_deref(), Some(update), "{}", told(&h));
    let days: &[&[Option<&str>]] = &[&[Some("2026-01-02")], &[Some("2026-01-13")], &[None]];
    let mut one = mssql_items_tab(&["d"], days, false);
    let listed = FakeClipboard::attach(&mut one, false, &[]);
    one.command("copy in all");
    let list = "(CAST(N'2026-01-02' AS date), CAST(N'2026-01-13' AS date))";
    assert_eq!(listed.last().as_deref(), Some(list), "{}", told(&one));
    for scope in ["fetched", "all"] {
        let mut h = mssql_items_tab(&cols, rows, scope == "all");
        let path = dir.join(format!("date-{scope}.sql"));
        mssql_export(&mut h, scope, &path, &cols, rows);
        let written = std::fs::read_to_string(&path).ok();
        assert_eq!(written.as_deref(), Some(format!("{insert}\n").as_str()), "{scope}: {}", status(&h));
    }
}
