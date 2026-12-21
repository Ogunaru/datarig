//! The transaction open on a tab's session: manual commit (an environment's `commit =
//! "manual"`), and committing or rolling back any open transaction (one the session opened for
//! manual commit, or the user's own `BEGIN`).
//!
//! With manual commit each run says, statement by statement, which may write
//! (`TxRule::Manual`): the session opens a transaction right before the first of them and it
//! stays open until the user commits or rolls it back (`tx.commit`, `tx.rollback`, or a
//! `COMMIT` they type). Plain reads before it run without one. The app never commits by itself.
//!
//! Before a run is sent, statements that cannot work with the open transaction are refused or
//! asked about ([`App::tx_check`]): PostgreSQL's statements that refuse a transaction block
//! (`VACUUM`, `CREATE INDEX CONCURRENTLY`, …) are refused while one is open, and with manual
//! commit and none open they ask (they run on their own and cannot be rolled back); MySQL's
//! statements that commit the open transaction first ask with manual commit, and `LOCK TABLES`
//! is refused there.
//!
//! What the open transaction did is kept per tab in memory ([`OpenTx`]: the statements that may
//! have written and succeeded, with their rows), for the status bar and the summary; a run the
//! session rolled back leaves it.

use super::action::Action;
use super::idle::TX_ROLLBACK_SERVER_MARGIN;
use super::*;
use crate::keymap::Ctx;
use datarig_core::driver::{TxRule, TxStep as Step};
use datarig_core::engine::{DdlLock, Fact, TxAsk, TxNote, TxRefusal, TxStatement};
use datarig_core::policy::format_timeout;
use datarig_core::sql::dialect::Dialect;
use datarig_core::sql::risk::TxStep;
use std::collections::VecDeque;
use std::time::SystemTime;

/// The most statements a tab's transaction log keeps (the oldest go first; the counts go on).
pub const TX_LOG_CAP: usize = 200;

/// From this long idle on, the status bar says for how long the open transaction is idle.
pub const IDLE_SHOWN: Duration = Duration::from_secs(60);

/// A statement the open transaction ran that may have written, and succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxEntry {
    /// The run it was part of.
    pub run: u64,
    /// Its first line (cut).
    pub sql: String,
    /// The rows it changed, as the server said (0 when it did not say).
    pub rows: u64,
    pub elapsed: Option<Duration>,
}

/// The transaction block open on a tab's session.
#[derive(Clone, Debug)]
pub struct OpenTx {
    /// The session opened it for manual commit (else the user's `BEGIN`, or a session without
    /// autocommit).
    pub manual: bool,
    /// When it began, by the app's clock (what counts time) and the wall clock (what is shown:
    /// the app's clock may stand still while the machine sleeps).
    pub began: Instant,
    pub began_wall: SystemTime,
    /// The last [`TX_LOG_CAP`] statements it ran that may have written, oldest first.
    pub log: VecDeque<TxEntry>,
    /// Every such statement, and the rows they changed (past the log's cap too).
    pub changes: u64,
    pub rows: u64,
    /// What the last run booked into it: its id, statements and rows (undone when the session
    /// rolls that run back).
    last_run: Option<(u64, u64, u64)>,
    /// When a statement last ran in it (or it began), by the app's clock and the wall clock: it
    /// is idle since.
    pub last_active: Instant,
    pub last_active_wall: SystemTime,
    /// It stayed idle past the environment's `tx_idle_warning` since then (said once).
    pub warned: bool,
    /// How long it may sit idle before the app rolls it back (the session stays): the
    /// environment's `tx_idle_rollback` when it began, for a transaction opened for manual
    /// commit. A change of the environment applies from the next transaction, as PostgreSQL's
    /// server limit set with it does.
    pub rollback: Option<Duration>,
    /// How many levels it has, as the server said (SQL Server's `@@TRANCOUNT`; one for a
    /// server whose transactions do not nest).
    pub levels: u32,
}

impl OpenTx {
    pub fn new(manual: bool, began: Instant, began_wall: SystemTime) -> Self {
        Self {
            manual,
            began,
            began_wall,
            log: VecDeque::new(),
            changes: 0,
            rows: 0,
            last_run: None,
            last_active: began,
            last_active_wall: began_wall,
            warned: false,
            rollback: None,
            levels: 1,
        }
    }

    /// A statement ran in it at `now` (`wall` by the wall clock): it is not idle (a new idle
    /// period starts after).
    pub fn touch(&mut self, now: Instant, wall: SystemTime) {
        self.last_active = now;
        self.last_active_wall = wall;
        self.warned = false;
    }

    /// How long it has been idle at `now` (`wall` by the wall clock), by whichever clock says
    /// more: the app's clock stands still while the machine sleeps.
    pub fn idle_either(&self, now: Instant, wall: SystemTime) -> Duration {
        let app = now.saturating_duration_since(self.last_active);
        app.max(wall.duration_since(self.last_active_wall).unwrap_or_default())
    }

    /// How long it has been idle at `now` (nothing while a statement runs: `running`).
    pub fn idle(&self, now: Instant, running: bool) -> Duration {
        if running { Duration::ZERO } else { now.saturating_duration_since(self.last_active) }
    }

    fn push(&mut self, e: TxEntry) {
        self.changes += 1;
        self.rows += e.rows;
        match &mut self.last_run {
            Some((run, n, rows)) if *run == e.run => (*n, *rows) = (*n + 1, *rows + e.rows),
            last => *last = Some((e.run, 1, e.rows)),
        }
        if self.log.len() == TX_LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(e);
    }

    /// An Apply ran in it: one entry, whose `writes` statements count as its changes.
    pub fn book_apply(&mut self, e: TxEntry, writes: u64) {
        self.changes += writes;
        self.rows += e.rows;
        if self.log.len() == TX_LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(e);
    }

    /// Run `run` was rolled back by the session: what it did is not in the transaction.
    pub fn undo_run(&mut self, run: u64) {
        if let Some((r, n, rows)) = self.last_run.take_if(|(r, ..)| *r == run) {
            self.changes = self.changes.saturating_sub(n);
            self.rows = self.rows.saturating_sub(rows);
            self.log.retain(|e| e.run != r);
        }
    }
}

/// A commit or rollback the app asked for (`DbCommand::EndTx`), not answered yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ending {
    pub id: u64,
    pub commit: bool,
    /// The app rolls back by itself a transaction idle past its limit (else the user asked).
    pub idle: Option<IdleEnd>,
}

/// A rollback the app sent for a transaction idle past its `tx_idle_rollback`
/// ([`App::tx_rollback_limit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleEnd {
    /// The limit it sat idle for.
    pub limit: Duration,
    /// How long the session may take to answer.
    pub wait: Duration,
    /// By when the session must answer (the app's clock); past it the app closes the session
    /// instead (the server rolls back then).
    pub by: Instant,
}

/// Why a statement of a run asks before it runs, beyond its risk: what it does to the open
/// transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxReason {
    /// PostgreSQL refuses it inside a transaction block: with manual commit it runs on its own,
    /// at once, and cannot be rolled back.
    OutsideTx,
    /// MySQL commits the open transaction before it runs: what the transaction did so far.
    ImplicitCommit { statements: u64, rows: u64 },
    /// A procedure that commits by itself, to run once outside a transaction: it takes effect
    /// at once and cannot be rolled back.
    CommitsItself,
}

/// What [`App::tx_check`] found in a run.
#[derive(Default)]
pub(super) struct TxCheck {
    /// It does not run: why.
    pub refused: Option<Notice>,
    /// Statements that ask, by their place in the run.
    pub reasons: Vec<(usize, TxReason)>,
    /// What the run's Messages say once it is sent.
    pub notes: Vec<Notice>,
}

/// How `sql` stands to a transaction block by its first words: opens one (`BEGIN`, `START
/// TRANSACTION`), ends one (`COMMIT`, `END`, `ROLLBACK` but not `ROLLBACK TO`, `ABORT`, `PREPARE
/// TRANSACTION`; `… AND CHAIN` opens the next at once), or neither (`None`).
fn block_change(sql: &str, dialect: Dialect) -> Option<bool> {
    let words: Vec<String> = datarig_core::sql::lexer::lex_in(sql, dialect)
        .into_iter()
        .filter(|t| t.is_word())
        .take(4)
        .map(|t| t.text(sql).to_ascii_uppercase())
        .collect();
    let w = |i: usize| words.get(i).map(String::as_str);
    let chain = words.windows(2).any(|p| p[0] == "AND" && p[1] == "CHAIN");
    match w(0) {
        Some("BEGIN" | "START") => Some(true),
        Some("ROLLBACK") if w(1) == Some("TO") || w(2) == Some("TO") => None,
        Some("COMMIT" | "END" | "ROLLBACK" | "ABORT") => Some(chain),
        Some("PREPARE") if w(1) == Some("TRANSACTION") => Some(false),
        _ => None,
    }
}

/// `d` as a clock shows it: `4:12`, `1:02:03`.
pub fn fmt_clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

impl Tab {
    /// The statements of the last run that ended in the open transaction and may have written
    /// go into its log (once each).
    pub(super) fn book_tx(&mut self) {
        let e = &mut self.exec;
        let (Some(tx), Some(from)) = (e.tx.as_mut(), e.tx_from) else { return };
        let run = e.run_id;
        let start = if e.booked.0 == run { e.booked.1.max(from) } else { from };
        let mut next = start;
        for (i, s) in e.run.statements.iter().enumerate().skip(start) {
            use super::runlog::StatementOutcome as O;
            let rows = match &s.outcome {
                O::Waiting | O::Running => break,
                O::Affected(n) => Some(*n),
                O::Rows { .. } | O::Command(_) => Some(0),
                O::Failed(_) | O::Cancelled | O::NotRun => None,
            };
            next = i + 1;
            if let Some(rows) = rows
                && e.prepared.tx_step(&s.sql) == TxStep::Opens
            {
                tx.push(TxEntry { run, sql: super::runlog::excerpt(&s.sql, 80), rows, elapsed: s.elapsed });
            }
        }
        e.booked = (run, next);
    }
}

impl App {
    /// The current time of the wall clock (tests pass their own).
    pub fn wall_now(&self) -> SystemTime {
        (self.wall)()
    }

    /// How long the open transaction `tx` has been open: by the wall clock (it goes on while the
    /// machine sleeps), by the app's clock when the wall clock went back.
    pub fn tx_elapsed(&self, tx: &OpenTx) -> Duration {
        self.wall_now().duration_since(tx.began_wall).unwrap_or_else(|_| self.now().saturating_duration_since(tx.began))
    }

    /// Tab `id` commits by hand: its rules say so and its driver can (the session's word once it
    /// is open, else the driver's).
    pub fn manual_commit(&self, id: TabId) -> bool {
        let Some(t) = self.tabs.get(id) else { return false };
        let can = match &t.exec.session {
            Some(s) => s.caps.manual_commit,
            None => self.profile_capabilities(t.profile).is_some_and(|c| c.manual_commit),
        };
        can && self.tab_rules(t).commit.manual()
    }

    /// How the statements of a run in tab `id` stand to a transaction: `TxRule::Auto` unless the
    /// tab commits by hand; then each statement's step as the tab's classifier sees it (with
    /// what the run prepares before it), and PostgreSQL's idle limit for the transaction.
    /// `as_is`: every statement runs as it is (a procedure the user chose to run outside a
    /// transaction).
    pub(super) fn tx_rule(&self, id: TabId, statements: &[String], as_is: bool) -> TxRule {
        if !self.manual_commit(id) {
            return TxRule::Auto;
        }
        let Some(t) = self.tabs.get(id) else { return TxRule::Auto };
        let mut c = t.exec.prepared.clone();
        let steps = statements
            .iter()
            .map(|sql| {
                let step = match c.tx_step(sql) {
                    _ if as_is => Step::AsIs,
                    TxStep::Opens => Step::Open,
                    TxStep::ReadOutside => Step::ReadOnly,
                    TxStep::Outside => Step::AsIs,
                };
                c.classify(sql);
                step
            })
            .collect();
        TxRule::Manual { steps, idle_timeout: self.manual_idle_timeout(t) }
    }

    /// The idle limit the server gets for a transaction tab `t` opens for manual commit.
    /// `tx_idle_rollback`: the app rolls the idle transaction back itself (`App::idle_tick`);
    /// a server that may be given one (PostgreSQL's) also gets the limit,
    /// [`TX_ROLLBACK_SERVER_MARGIN`] later, for the transaction only: it ends the session when
    /// the app could not (stalled, gone).
    pub(super) fn manual_idle_timeout(&self, t: &Tab) -> Option<Duration> {
        let offered = match t.exec.prepared.language().engine().spec().session.server_idle_limit() {
            Fact::Known(()) => true,
            Fact::No(_) | Fact::Unknown(_) => false,
        };
        self.tab_rules(t).tx_idle_rollback.filter(|_| offered).map(|d| d + TX_ROLLBACK_SERVER_MARGIN)
    }

    /// What `statements` do to the transaction of tab `id`, statement by statement, as the tab
    /// follows it while the run goes on (a statement that opens a transaction with manual
    /// commit, a `BEGIN`, a `COMMIT`, MySQL's implicit commit): refused (PostgreSQL's
    /// statements that refuse a transaction block, while one is open; MySQL's `LOCK TABLES`
    /// with manual commit), asked about (see [`TxReason`]), or noted in the run's Messages (an
    /// enum value added in a transaction; MySQL's DDL with manual commit and none open).
    pub(super) fn tx_check(&self, id: TabId, statements: &[String]) -> TxCheck {
        let mut out = TxCheck::default();
        let Some(t) = self.tabs.get(id) else { return out };
        let manual = self.manual_commit(id);
        let rules = t.exec.prepared.language().engine().spec().tx;
        let mut open = t.exec.user_tx();
        // What the open transaction did before the run; once a statement of the run ends it, none.
        let (mut changes, mut rows) = t.exec.tx.as_ref().map_or((0, 0), |x| (x.changes, x.rows));
        // Statements of this run that may write in the open transaction before a later one.
        let mut pending = 0u64;
        let mut c = self.classifier(id);
        let step_text = |i: usize| (i + 1).to_string();
        for (i, sql) in statements.iter().enumerate() {
            let step = c.tx_step(sql);
            let r = c.classify(sql);
            let v = rules.statement(&TxStatement { sql, risk: &r, step, open, manual });
            if let Some(refused) = v.refused {
                out.refused = Some(match refused {
                    TxRefusal::NoTxBlock => {
                        let (commit, rollback) = self.tx_keys();
                        let sql = super::runlog::excerpt(sql, 40);
                        Notice::new(Msg::TxNoTxBlockRefused { sql, commit, rollback }, Level::Error)
                    }
                    TxRefusal::LockTables => Notice::new(Label::TxLockTablesRefused, Level::Error),
                });
                return out;
            }
            match v.ask {
                Some(TxAsk::OutsideTx) => out.reasons.push((i, TxReason::OutsideTx)),
                Some(TxAsk::ImplicitCommit) => {
                    let statements = changes + pending;
                    out.reasons.push((i, TxReason::ImplicitCommit { statements, rows }));
                }
                None => {}
            }
            // DDL in a transaction holds its lock until the transaction ends: said, with what
            // waits for it.
            for note in v.notes {
                let step = step_text(i);
                let m = match note {
                    TxNote::MysqlDdl => Msg::TxMysqlDdl { step },
                    TxNote::EnumValue => Msg::TxEnumValue { step },
                    TxNote::DdlLock(DdlLock::Exclusive(target)) => Msg::TxDdlLockExclusive { step, target },
                    TxNote::DdlLock(DdlLock::DropIndex(target)) => Msg::TxDdlLockDropIndex { step, target },
                    TxNote::DdlLock(DdlLock::Share(target)) => Msg::TxDdlLockShare { step, target },
                    TxNote::DdlLock(DdlLock::Kept(target)) => Msg::TxDdlLockKept { step, target },
                };
                out.notes.push(Notice::new(m, Level::Warning));
            }
            if v.ends_tx {
                open = false;
                (changes, rows, pending) = (0, 0, 0);
            }
            match t.exec.prepared.language().sql_dialect().and_then(|d| block_change(sql, d)) {
                Some(o) => {
                    open = o;
                    (changes, rows, pending) = (0, 0, 0);
                }
                None if step == TxStep::Opens && (open || manual) => {
                    open = true;
                    pending += 1;
                }
                None => {}
            }
        }
        out
    }

    /// The keys that commit and roll back, as the messages name them.
    pub(super) fn tx_keys(&self) -> (String, String) {
        (self.key_for(Action::TxCommit, Ctx::Nav), self.key_for(Action::TxRollback, Ctx::Nav))
    }

    /// The active tab can commit or roll back now: a transaction is open on a session that can
    /// end it, and nothing runs there.
    pub fn tx_endable(&self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let t = self.tab();
        t.exec.user_tx() && t.exec.session.as_ref().is_some_and(|s| s.caps.manual_commit) && !self.tab_busy(t.id)
    }

    /// Commit (`commit`) or roll back the active tab's open transaction. Refused while nothing
    /// is open, while something runs, and (a commit) when the transaction failed.
    pub(super) fn end_tx(&mut self, commit: bool) {
        if self.tabs.is_empty() {
            return;
        }
        let id = self.tab().id;
        self.end_tx_in(id, commit);
    }

    /// End tab `id`'s open transaction ([`App::end_tx`]): whether the request went out.
    pub(super) fn end_tx_in(&mut self, id: TabId, commit: bool) -> bool {
        let Some(t) = self.tabs.get(id) else { return false };
        let refused = if !t.exec.user_tx() {
            Some(Notice::new(Label::TxNone, Level::Warning))
        } else if let Some(idle) = t.exec.ending.and_then(|e| e.idle) {
            // The app rolls it back already: the tab says how that ends.
            Some(Notice::new(Msg::TxIdleRollingBack { time: format_timeout(Some(idle.limit)) }, Level::Warning))
        } else if self.tab_busy(id) {
            let key = self.key_for(Action::CancelQuery, Ctx::Nav);
            Some(Notice::new(Msg::QueryBusy { key }, Level::Warning))
        } else if commit && t.exec.tx_aborted {
            let key = self.key_for(Action::TxRollback, Ctx::Nav);
            Some(Notice::new(Msg::TxOnlyRollback { key }, Level::Warning))
        } else if !t.exec.session.as_ref().is_some_and(|s| s.caps.manual_commit) {
            Some(Notice::new(Label::TxNotSupported, Level::Warning))
        } else {
            None
        };
        if let Some(n) = refused {
            if self.tab().id == id {
                self.flash(n);
            } else {
                self.tab_status(id, n);
            }
            return false;
        }
        self.query_seq += 1;
        let qid = self.query_seq;
        if let Some(t) = self.tabs.get_mut(id) {
            t.exec.ending = Some(Ending { id: qid, commit, idle: None });
            t.exec.last_end = None;
        }
        let label = if commit { Label::TxCommitting } else { Label::TxRollingBack };
        self.tab_status(id, Notice::new(label, Level::Info));
        self.send_tab(id, DbCommand::EndTx { id: qid, commit });
        true
    }

    /// What the active tab's open transaction did: the summary dialog ([`TxSummary`]).
    ///
    /// [`TxSummary`]: super::overlay::TxSummary
    pub(super) fn tx_summary(&mut self) {
        if self.tabs.is_empty() || !self.tab().exec.user_tx() || self.tab().exec.tx.is_none() {
            return self.flash(Notice::new(Label::TxNone, Level::Info));
        }
        let tab = self.tab().id;
        self.overlays.close(OverlayKind::Commands);
        self.overlays.close(OverlayKind::WhichKey);
        self.key_state.clear();
        let s = super::overlay::TxSummary { tab, scroll: 0, buttons: Default::default() };
        self.overlays.push(Overlay::TxSummary(s));
    }

    /// The summary closes by itself: its transaction ended, or its tab went. Its keys are
    /// ignored in the results for a moment ([`App::guard_answers`]), so a `c` meant to commit
    /// never acts there (where it opens the chart) without saying the summary had closed.
    pub(crate) fn tx_summary_gone(&mut self) {
        self.overlays.close(OverlayKind::TxSummary);
        self.guard_answers(Label::TxSummaryClosed);
    }

    /// The summary's buttons, the one that changes nothing first: Close, Roll back, Commit (not
    /// for a failed transaction), each with the key it presses.
    pub fn tx_summary_buttons(&self) -> Vec<(Label, KeyCode)> {
        let aborted = self.overlays.tx_summary().and_then(|s| self.tabs.get(s.tab)).is_some_and(|t| t.exec.tx_aborted);
        let mut b = vec![(Label::DialogButtonClose, KeyCode::Esc), (Label::TxButtonRollbackNow, KeyCode::Char('r'))];
        if !aborted {
            b.push((Label::TxButtonCommitNow, KeyCode::Char('c')));
        }
        b
    }

    /// Keys of the summary: `c` commits, `r` rolls back (both close it), `Esc`, `q` and `Enter`
    /// close it, `j`/`k` and the arrows scroll. Held keys only scroll.
    pub(super) fn tx_summary_key(&mut self, key: KeyEvent, repeat: bool) {
        let Some(s) = self.overlays.tx_summary_mut() else { return };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => s.scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => s.scroll = s.scroll.saturating_sub(1),
            _ if repeat => {}
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.overlays.close(OverlayKind::TxSummary),
            KeyCode::Char(c @ ('c' | 'r')) => {
                let tab = s.tab;
                if c == 'c' && !self.tx_summary_buttons().iter().any(|b| b.1 == KeyCode::Char('c')) {
                    let key = self.key_for(Action::TxRollback, Ctx::Nav);
                    return self.flash(Notice::new(Msg::TxOnlyRollback { key }, Level::Warning));
                }
                self.overlays.close(OverlayKind::TxSummary);
                self.end_tx_in(tab, c == 'c');
            }
            _ => {}
        }
    }

    /// The status bar's words for the active tab's open transaction: `TX open · 3 changes ·
    /// 120 rows · 4:12` (`None`: none is open, or it failed: the bar says that instead).
    pub fn tx_status(&self) -> Option<String> {
        let e = &self.tab().exec;
        let tx = e.tx.as_ref().filter(|_| e.user_tx() && !e.tx_aborted)?;
        let mut parts = vec![
            self.i18n.label(Label::StatusTxOpen).to_string(),
            self.i18n.msg(&Msg::TxChanges { count: tx.changes }).to_string(),
            self.i18n.msg(&Msg::TxRows { count: tx.rows }).to_string(),
            fmt_clock(self.tx_elapsed(tx)),
        ];
        // Idle a minute or more: for how long; past the warning, that it holds its locks.
        let idle = tx.idle(self.now(), self.tab_busy(self.tab().id));
        if idle >= IDLE_SHOWN || tx.warned {
            parts.push(self.i18n.msg(&Msg::StatusTxIdle { time: fmt_clock(idle) }).to_string());
        }
        if tx.warned {
            parts.push(self.i18n.label(Label::StatusTxHoldingLocks).to_string());
        }
        // Nested: a `COMMIT` of the user's ends only the innermost level.
        if tx.levels > 1 {
            parts.push(self.i18n.msg(&Msg::StatusTxLevels { count: u64::from(tx.levels) }).to_string());
        }
        Some(parts.join(" · "))
    }

    /// Tab `t`'s open transaction stayed idle past its environment's warning.
    pub fn tx_idle_warned(t: &Tab) -> bool {
        t.exec.user_tx() && t.exec.tx.as_ref().is_some_and(|x| x.warned)
    }

    /// When the next idle warning is due (the earliest over the tabs with an open, idle
    /// transaction not warned yet, under their environments' `tx_idle_warning`; idle time by the
    /// app's clock or the wall clock, whichever says more).
    pub(super) fn tx_idle_due(&self) -> Option<Instant> {
        let (now, wall) = (self.now(), self.wall_now());
        self.tabs
            .iter()
            .filter(|t| t.exec.user_tx() && !self.tab_busy(t.id))
            .filter_map(|t| {
                let tx = t.exec.tx.as_ref().filter(|x| !x.warned)?;
                Some(now + self.tab_rules(t).tx_idle_warning?.saturating_sub(tx.idle_either(now, wall)))
            })
            .min()
    }

    /// The idle warnings due at `now`: one notice for each open transaction idle past its
    /// environment's `tx_idle_warning` (once per idle period). Nothing is ended.
    pub(super) fn tx_idle_tick(&mut self, now: Instant) {
        let wall = self.wall_now();
        let due: Vec<(TabId, usize, Duration)> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.exec.user_tx() && !self.tab_busy(t.id))
            .filter_map(|(i, t)| {
                let tx = t.exec.tx.as_ref().filter(|x| !x.warned)?;
                let limit = self.tab_rules(t).tx_idle_warning?;
                let idle = tx.idle_either(now, wall);
                (idle >= limit).then_some((t.id, i, idle))
            })
            .collect();
        for (id, i, idle) in due {
            if let Some(tx) = self.tabs.get_mut(id).and_then(|t| t.exec.tx.as_mut()) {
                tx.warned = true;
            }
            let (commit, rollback) = self.tx_keys();
            let (tab, time) = ((i + 1).to_string(), fmt_clock(idle));
            // A failed transaction can only be rolled back.
            let m = match self.tabs.get(id).is_some_and(|t| t.exec.tx_aborted) {
                true => Msg::TxIdleWarningAborted { tab, time, rollback },
                false => Msg::TxIdleWarning { tab, time, commit, rollback },
            };
            let n = Notice::new(m, Level::Warning);
            if let Some(t) = self.tabs.get_mut(id) {
                t.exec.run.notes.push(n.clone());
            }
            // Said where the user looks: the tab's status, and the status bar from another tab.
            self.tab_status(id, n.clone());
            self.status = Some(n);
        }
    }

    /// When the active tab's open transaction's time shown next changes (its next whole
    /// second), by the app's clock; `None` when the status bar shows none.
    pub(super) fn tx_tick_due(&self, now: Instant) -> Option<Instant> {
        if self.tabs.is_empty() {
            return None;
        }
        let e = &self.tab().exec;
        let tx = e.tx.as_ref().filter(|_| e.user_tx() && !e.tx_aborted)?;
        let open = now.saturating_duration_since(tx.began);
        let frac = Duration::from_nanos(u64::from(open.subsec_nanos()));
        Some(now + (Duration::from_secs(1) - frac))
    }

    /// Ask whether to run the procedure that commits by itself, which failed as the first
    /// statement of the transaction opened for it in tab `id`, once outside a transaction: the
    /// run confirmation (the connection, its environment, the statement), bound to the tab, its
    /// binding and its session; `y` runs it as it is, anything else leaves it unrun.
    pub(super) fn offer_outside(&mut self, id: TabId) {
        let Some(t) = self.tabs.get_mut(id) else { return };
        let Some(sql) = t.exec.outside_offer.take() else { return };
        let Some(pid) = t.profile else { return };
        let item = super::safety::Dangerous {
            index: 0,
            why: None,
            tx: Some(TxReason::CommitsItself),
            no_where: None,
            explain: false,
            target: None,
            sql: sql.clone(),
        };
        // The user said yes to what the statement's risk asks for when it was run first.
        let before = self.dangerous(id, pid, std::slice::from_ref(&sql));
        let read_in = self.tab_prepared_language(id);
        self.ask_before_run_as(id, pid, vec![sql], vec![item], true, read_in);
        if let Some(c) = self.overlays.pushed_run_confirm_mut() {
            c.approved.extend(before);
        }
    }
}

/// A question's answer that goes on once the open transactions it ends were committed or
/// rolled back, one tab at a time ([`App::tx_choice`]).
pub(super) struct PendingEnd {
    pub action: ConfirmAction,
    /// Commit (a failed transaction is rolled back instead), or roll back.
    pub commit: bool,
    /// A commit where some of the transactions failed (those are rolled back).
    pub mixed: bool,
    /// The tabs still to end, in order, each with whether it is committed (a commit rolls back
    /// the ones the question said had failed: decided when it was answered).
    pub tabs: VecDeque<(TabId, bool)>,
    /// The tab whose end the server is asked for now.
    pub current: Option<TabId>,
    /// How many tabs it ends in all, and how many were asked for so far.
    pub total: usize,
    pub asked: usize,
}

impl App {
    /// The tabs a yes to `action` would end the session of.
    fn ended_by(&self, action: ConfirmAction) -> Vec<TabId> {
        let of_profile = |p| self.tabs.iter().filter(|t| t.profile == Some(p)).map(|t| t.id).collect();
        match action {
            ConfirmAction::CloseTab(t) | ConfirmAction::SetConnection(t) | ConfirmAction::SetContext(t) => vec![t],
            ConfirmAction::Disconnect { id, .. } | ConfirmAction::DeleteProfile(id) => of_profile(id),
            ConfirmAction::Quit => self.tabs.iter().map(|t| t.id).collect(),
            _ => Vec::new(),
        }
    }

    /// What a yes to `action` does, as the keys and the waiting status say it.
    fn go_label(action: ConfirmAction) -> Label {
        match action {
            ConfirmAction::Quit => Label::TxGoQuit,
            ConfirmAction::Disconnect { .. } => Label::TxGoDisconnect,
            ConfirmAction::DeleteProfile(_) => Label::TxGoDelete,
            ConfirmAction::SetConnection(_) | ConfirmAction::SetContext(_) => Label::TxGoSwitch,
            _ => Label::TxGoClose,
        }
    }

    /// The open question (of `action`) offers to commit or roll back first when every
    /// transaction its answer would end is one the app can end (the user's block on a session
    /// that ends it on request), nothing runs or waits in those tabs (a running statement
    /// keeps today's question: cancelling it comes first), and no other answer waits for its
    /// transactions to end. Its lines say what each holds. The question is the one just asked
    /// (open, or waiting to open).
    pub(super) fn offer_tx_choices(&mut self) {
        let Some(action) = self.overlays.pushed_confirm().map(|c| c.action) else { return };
        if self.pending_end.is_some() {
            return;
        }
        let tabs = self.ended_by(action);
        let at_risk: Vec<TabId> =
            tabs.iter().copied().filter(|id| self.tabs.get(*id).is_some_and(|t| t.exec.tx_at_risk())).collect();
        if at_risk.is_empty() || tabs.iter().any(|id| self.tab_busy(*id)) {
            return;
        }
        let endable = |t: &Tab| t.exec.user_tx() && t.exec.session.as_ref().is_some_and(|s| s.caps.manual_commit);
        if !at_risk.iter().all(|id| self.tabs.get(*id).is_some_and(endable)) {
            return;
        }
        // A failed transaction can only be rolled back; the others may still be committed.
        let failed_tabs: Vec<(usize, TabId)> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| at_risk.contains(&t.id) && t.exec.tx_aborted)
            .map(|(i, t)| (i + 1, t.id))
            .collect();
        let failed: Vec<String> = failed_tabs.iter().map(|(n, _)| n.to_string()).collect();
        let commit = failed.len() < at_risk.len();
        let several =
            matches!(action, ConfirmAction::Quit | ConfirmAction::Disconnect { .. } | ConfirmAction::DeleteProfile(_));
        let mut lines = Vec::new();
        for id in &at_risk {
            let Some((i, t)) = self.tabs.iter().enumerate().find(|(_, t)| t.id == *id) else { continue };
            let Some(tx) = t.exec.tx.as_ref() else { continue };
            let rows = self.i18n.msg(&Msg::TxRows { count: tx.rows }).to_string();
            let time = fmt_clock(self.tx_elapsed(tx));
            lines.push(match several {
                true => Msg::TxPendingTab { tab: (i + 1).to_string(), count: tx.changes, rows, time },
                false => Msg::TxPending { count: tx.changes, rows, time },
            });
        }
        let n = at_risk.len() as u64;
        let ends = at_risk.iter().filter_map(|id| self.tabs.get(*id).map(|t| (*id, t.exec.tx_epoch))).collect();
        if let Some(c) = self.overlays.pushed_confirm_mut() {
            let failed_ids = failed_tabs.iter().map(|(_, id)| *id).collect();
            c.tx = Some(super::overlay::TxChoices { commit, failed: failed_ids, ends });
            // Several tabs' transactions: said so.
            if action == ConfirmAction::Quit && n > 1 {
                c.text = Msg::QuitTxTabs { count: n };
            }
            c.details.extend(lines);
            if commit && !failed.is_empty() {
                let count = failed.len() as u64;
                c.details.push(Msg::TxChoiceFailedTabs { count, tabs: failed.join(", ") });
            }
        }
    }

    /// The keys line of a question that offers to commit or roll back first.
    pub fn tx_choice_keys(&self, action: ConfirmAction, commit: bool) -> Localized {
        let go = self.i18n.label(Self::go_label(action)).to_string();
        self.i18n.msg(&match commit {
            true => Msg::TxChoiceKeys { go },
            false => Msg::TxChoiceKeysRollback { go },
        })
    }

    /// `c` (`commit`) or `r` on a question that offers it: end the open transactions its answer
    /// would end, one tab at a time (a commit rolls back the ones that failed), and go on with the answer once the server confirmed each.
    /// The first that does not end as asked (a failed commit, a rollback instead, an unknown
    /// outcome, a lost connection) stops it all: nothing more is ended and the answer does not
    /// go on; the tab says why. While it waits the status bar says so, and `Esc` stops waiting.
    pub(super) fn tx_choice(&mut self, commit: bool) {
        let Some(action) = self.overlays.confirm().map(|c| c.action) else { return };
        let ends = self.overlays.confirm().and_then(|c| c.tx.as_ref()).map(|x| x.ends.clone()).unwrap_or_default();
        let failed = self.overlays.confirm().and_then(|c| c.tx.as_ref()).map(|x| x.failed.clone()).unwrap_or_default();
        self.overlays.close(OverlayKind::Confirm);
        if self.pending_end.is_some() {
            return self.flash(Notice::new(Label::TxEndBusy, Level::Warning));
        }
        // A transaction the question offered to end is being rolled back for sitting idle: the
        // tab says how that ends; nothing else is done.
        let idle = ends
            .iter()
            .find(|(id, _)| self.tabs.get(*id).is_some_and(|t| t.exec.ending.is_some_and(|e| e.idle.is_some())));
        if let Some((id, _)) = idle {
            let tab = self.tabs.iter().position(|t| t.id == *id).map_or_else(String::new, |i| (i + 1).to_string());
            self.status = Some(Notice::new(Msg::TxEndIdleRollingBack { tab }, Level::Warning));
            return;
        }
        // A transaction the question offered to end ended meanwhile (rolled back for sitting
        // idle, its session closed): nothing is done, and nothing is said to be committed.
        let gone = ends
            .iter()
            .find(|(id, epoch)| !self.tabs.get(*id).is_some_and(|t| t.exec.user_tx() && t.exec.tx_epoch == *epoch));
        if let Some((id, _)) = gone {
            let tab = self.tabs.iter().position(|t| t.id == *id).map_or_else(String::new, |i| (i + 1).to_string());
            self.status = Some(Notice::new(Msg::TxEndGone { tab }, Level::Warning));
            return;
        }
        // A tab the question said had failed is rolled back, whatever it says now; a tab that
        // failed since is asked to commit as answered, and stops it all (it rolls back instead).
        let tabs: VecDeque<(TabId, bool)> = self
            .ended_by(action)
            .into_iter()
            .filter(|id| self.tabs.get(*id).is_some_and(|t| t.exec.user_tx()))
            .map(|id| (id, commit && !failed.contains(&id)))
            .collect();
        let total = tabs.len();
        let mixed = commit && tabs.iter().any(|(_, c)| !c);
        self.pending_end = Some(PendingEnd { action, commit, mixed, tabs, current: None, total, asked: 0 });
        self.end_next();
    }

    /// The next tab of the pending answer: its transaction ended next; with none left, the
    /// answer goes on, unless something its answer would end runs or holds a transaction now
    /// (started meanwhile): then the question is asked again, as it is now.
    fn end_next(&mut self) {
        let Some(p) = self.pending_end.as_mut() else { return };
        let Some((id, commit)) = p.tabs.pop_front() else {
            let Some(p) = self.pending_end.take() else { return };
            let tabs = self.ended_by(p.action);
            let changed =
                tabs.iter().any(|id| self.tab_busy(*id) || self.tabs.get(*id).is_some_and(|t| t.exec.tx_at_risk()));
            if changed {
                return self.ask_again(p.action);
            }
            // Whatever ends the sessions now: nothing open is lost.
            return self.confirmed(p.action, None, None);
        };
        p.current = Some(id);
        p.asked += 1;
        if !self.tabs.get(id).is_some_and(|t| t.exec.user_tx()) {
            // Ended meanwhile (by the user, by the server, rolled back for sitting idle): a
            // rollback has nothing to do there; a commit asked for did not happen, so nothing
            // goes on.
            return if commit { self.end_stopped(id) } else { self.end_next() };
        }
        if !self.end_tx_in(id, commit) {
            self.end_stopped(id);
        }
    }

    /// Ask the question of `action` again (what its answer would end changed while the
    /// transactions were ended).
    fn ask_again(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Quit => self.request_quit(),
            ConfirmAction::CloseTab(id) => self.request_close(id),
            ConfirmAction::Disconnect { id, reconnect } => self.request_disconnect(id, reconnect),
            ConfirmAction::DeleteProfile(id) => self.request_delete_profile(id),
            ConfirmAction::SetConnection(tab) if self.tab().id == tab => self.request_set_connection(),
            ConfirmAction::SetContext(tab) if self.tab().id == tab => {
                let to = self.pending_context.clone().filter(|(t, _)| *t == tab).map(|(_, c)| c);
                self.request_set_context(to)
            }
            // The tab is not the active one any more: nothing switches.
            _ => self.flash(Notice::new(Label::TxEndChanged, Level::Warning)),
        }
    }

    /// Tab `id`'s session said something: when the pending answer waits for its transaction to
    /// end, go on (it ended as asked) or stop (it did not).
    pub(super) fn end_answered(&mut self, id: TabId) {
        if self.pending_end.as_ref().is_none_or(|p| p.current != Some(id)) {
            return;
        }
        let Some(t) = self.tabs.get(id) else { return self.end_stopped(id) };
        match t.exec.last_end {
            // Once the session says no transaction is open any more (`TxOpen(false)` after the
            // block's end): what goes on then sees nothing open, nothing rolled back.
            Some(true) if !t.exec.tx_at_risk() => self.end_next(),
            Some(true) => {}
            Some(false) => self.end_stopped(id),
            // Its session ended without an answer (closed, lost).
            None if t.exec.ending.is_none() && !t.exec.user_tx() => self.end_stopped(id),
            None => {}
        }
    }

    /// The pending answer stops at tab `id`: nothing more ends, and nothing goes on.
    fn end_stopped(&mut self, id: TabId) {
        let (commit, mixed) = self.pending_end.take().map_or((false, false), |p| (p.commit, p.mixed));
        let tab = self.tabs.iter().position(|t| t.id == id).map_or_else(String::new, |i| (i + 1).to_string());
        let m = match (commit, mixed) {
            (true, true) => Msg::TxEndStoppedMixed { tab },
            (true, false) => Msg::TxEndStoppedCommit { tab },
            (false, _) => Msg::TxEndStoppedRollback { tab },
        };
        self.status = Some(Notice::new(m, Level::Error));
    }

    /// Tab `id` closes (or goes with its profile): a pending answer that ends it or waits for it
    /// stops, and says so.
    pub(super) fn end_tab_gone(&mut self, id: TabId) {
        let Some(p) = self.pending_end.as_ref() else { return };
        if p.current == Some(id) || p.tabs.iter().any(|(t, _)| *t == id) {
            self.pending_end = None;
            self.flash(Notice::new(Label::TxEndTabGone, Level::Warning));
        }
    }

    /// `Esc` while an answer waits for transactions to end: it does not go on. What was asked
    /// of the server still ends as it does, and says so.
    pub(super) fn end_dropped(&mut self) -> bool {
        if self.pending_end.take().is_none() {
            return false;
        }
        self.flash(Notice::new(Label::TxEndDropped, Level::Warning));
        true
    }

    /// What the status bar says while an answer waits for transactions to end.
    pub fn end_pending_status(&self) -> Option<Localized> {
        let p = self.pending_end.as_ref()?;
        let go = self.i18n.label(Self::go_label(p.action)).to_string();
        let (n, total) = (p.asked.max(1).to_string(), p.total.to_string());
        Some(self.i18n.msg(&match (p.commit, p.mixed) {
            (true, true) => Msg::TxEndPendingMixed { n, total, go },
            (true, false) => Msg::TxEndPendingCommit { n, total, go },
            (false, _) => Msg::TxEndPendingRollback { n, total, go },
        }))
    }
}

impl App {
    /// The rules changed from `before`: a tab whose transaction was opened for manual commit
    /// while its rules now commit by themselves keeps that transaction (later statements join
    /// it; the user ends it), and says so. Whether one did.
    pub(super) fn commit_rule_changed(&mut self, before: &datarig_core::policy::Policies) -> bool {
        let tabs: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|t| t.exec.user_tx() && t.exec.tx.as_ref().is_some_and(|x| x.manual))
            .filter(|t| {
                let name = t.profile.and_then(|p| self.profile(p)).and_then(|p| p.policy.clone());
                let was = before.get(name.as_deref()).is_ok_and(|p| p.commit.manual());
                was && !self.tab_rules(t).commit.manual()
            })
            .map(|t| t.id)
            .collect();
        for id in &tabs {
            let n = Notice::new(Label::TxRuleChanged, Level::Warning);
            if let Some(t) = self.tabs.get_mut(*id) {
                t.exec.run.notes.push(n.clone());
            }
            self.tab_status(*id, n);
        }
        if !tabs.is_empty() {
            self.flash(Notice::new(Label::TxRuleChanged, Level::Warning));
        }
        !tabs.is_empty()
    }
}
