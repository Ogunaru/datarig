//! One session: the task that owns its connection, and the loop that answers its commands in
//! order. The app's side holds only the command channel and the canceller
//! ([`MssqlCanceller`]).
//!
//! **Transactions** are the server's: the transaction changes it reports (ENVCHANGE tokens) on
//! every response, read after each statement, and after a statement that failed or was
//! cancelled its `@@TRANCOUNT` (a rollback a failure caused is reported only with the next
//! response), never a guess from the text. Nesting is the
//! server's (`@@TRANCOUNT`: only the outermost `COMMIT` ends a transaction, a `ROLLBACK` ends
//! all of it). A transaction the server rolled back as a statement failed (`XACT_ABORT`, a
//! deadlock, a batch-aborting error) is said so ([`DbEvent::TxClosedBy`]). A transaction the
//! server dooms inside a batch is rolled back by the server when the batch ends, so none is left
//! between two runs. A transaction a statement ends that is not transaction control of the
//! user's own (a procedure that commits, a doomed one rolled back as its batch ends) is said so
//! too, with what the server reported.
//!
//! **Manual commit** ([`TxRule::Manual`](datarig_core::driver::TxRule)): right before a statement
//! the app says may write, while no transaction is open, the session sends `BEGIN TRANSACTION`
//! as a request of its own (put before the statement in its batch, it would break a statement
//! that must start one, such as `CREATE PROCEDURE`), then the statement. The transaction is said
//! open ([`DbEvent::ManualBegun`]) once the statement succeeded; when it fails, or the run fails
//! later, the transaction is rolled back right after the run's answer
//! ([`DbEvent::ManualRolledBack`]). No savepoint is set: a failure inside an open transaction is
//! what the server makes of it (the statement undone, or the whole transaction rolled back by
//! `XACT_ABORT` or a batch-aborting error, which a savepoint cannot stop), said as above.
//! `DbCommand::EndTx` commits every level of the transaction (a `COMMIT` ends only the innermost
//! of nested ones) or rolls it back.
//!
//! **Cancel.** A cancel belongs to its run ([`CancelMark`]): asked while the run waits, it stops
//! it before it starts; asked while it runs, the session stops reading, sends TDS's attention
//! signal on its own connection and reads to the server's acknowledgement, then asks the server
//! whether a transaction is still open (what the cancelled response said of it was not read).
//! A session the app dropped stops its statement the same way. A cancel the server does not
//! acknowledge loses the session.
//!
//! **Errors.** A statement that waited for a lock past `LOCK_TIMEOUT` (1222) is a lock wait
//! timeout, unless it may not have waited at all (the session's wait 0 or none, or
//! [`may_skip_lock_wait`]): then the server's message is said as it is. An error of severity 20
//! or more, or one of the connection, ends the session: the server closes it.

use crate::connect::{Conn, db_error, not_waited};
use crate::engine::capabilities;
use crate::{apply, meta, own, query};
use datarig_core::driver::{
    CancelMark, Canceller, DbCommand, DbError, DbEvent, ServerEnd, Session, SessionRole, TxOutcome,
};
use datarig_core::driver::{TxRule, TxStep};
use datarig_core::sql::risk::{Class, Classifier};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// How long the server may take to acknowledge a cancel.
const CANCEL_ACK_WAIT: Duration = Duration::from_secs(30);

/// Stops the run a session is at. The app's side holds the only strong reference: the session's
/// task holds a weak one, so it sees when the app dropped the session (dropping it wakes the
/// task).
pub(crate) struct MssqlCanceller {
    mark: Arc<CancelMark>,
    wake: Arc<Notify>,
}

impl MssqlCanceller {
    pub(crate) fn new() -> Self {
        Self { mark: Arc::default(), wake: Arc::default() }
    }
}

impl Canceller for MssqlCanceller {
    fn cancel(&self, run: u64) {
        if self.mark.ask(run) {
            self.wake.notify_one();
        }
    }
}

impl Drop for MssqlCanceller {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

/// The session the app holds: its command channel and its canceller, with the capabilities.
pub(crate) fn session(role: SessionRole, tx: UnboundedSender<DbCommand>, canceller: Arc<MssqlCanceller>) -> Session {
    Session::new(capabilities(), role, tx, canceller)
}

/// What a session's loop works with: its connection, and the rest ([`Io`]), apart so that a
/// result stream borrowing the connection leaves the rest usable.
pub(crate) struct Served {
    pub(crate) conn: Conn,
    pub(crate) io: Io,
    /// The database the profile names (empty: the login's default one).
    pub(crate) database: String,
    /// A read-only profile's session (its login proved to write nothing): it runs only what the
    /// statement classifier judges a read, and applies no edit.
    pub(crate) read_only: bool,
}

/// A session's events, commands and cancel, and what it last said of the transaction.
pub(crate) struct Io {
    events: UnboundedSender<DbEvent>,
    rx: UnboundedReceiver<DbCommand>,
    mark: Arc<CancelMark>,
    wake: Arc<Notify>,
    alive: Weak<MssqlCanceller>,
    /// Rows per page.
    pub(crate) page: usize,
    /// A transaction is open, as last said.
    open: bool,
    /// What the session's `TEXTSIZE` lets the server send ([`Served::textsize_before`]).
    pub(crate) textsize: TextSize,
    /// Whether the session's `IMPLICIT_TRANSACTIONS` is on (a statement then opens a
    /// transaction by itself), as the statements it ran say; `None`: not known
    /// ([`Served::implicit_before`]).
    pub(crate) implicit: Option<bool>,
    /// What the session last said of its settings ([`Served::settings_said`]): as it opened.
    as_opened: bool,
    /// The run under manual commit going on, if one is.
    pub(crate) manual: Option<Manual>,
    /// How many levels the open transaction has, as last said (0: none open).
    levels: u32,
    /// The levels the transaction the session opened for manual commit has, to be said once it
    /// is said open.
    begun_levels: Option<u32>,
}

/// A run under manual commit: the transaction it opened.
#[derive(Default)]
pub(crate) struct Manual {
    /// The statement before which the session opened a transaction, not said yet: it is said
    /// ([`DbEvent::ManualBegun`]) once the statement succeeded.
    pub(crate) opening: Option<usize>,
    /// The statement whose transaction the run opened.
    pub(crate) opened: Option<usize>,
    /// The run failed or was cancelled (its answer is a failure).
    pub(crate) failed: AtomicBool,
}

/// What the session's `TEXTSIZE` lets the server send of a `varchar(max)`, `nvarchar(max)`,
/// `varbinary(max)`, `text`, `ntext` or `image` value, as the statements the session ran say:
/// never read from the server, so no statement of the app's own comes between the user's
/// (one would change `@@ROWCOUNT`) ([`Served::textsize_before`], [`Served::textsize_after`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextSize {
    /// Every value whole: no limit (`-1`, or the largest, 2147483647).
    Whole,
    /// A limit: a longer value comes cut.
    Limited,
    /// Not known: a statement ran that may have changed it otherwise than `SET TEXTSIZE n` alone
    /// (a batch that names it, dynamic SQL, a procedure's call, one that failed), until `SET
    /// TEXTSIZE n` alone runs.
    Unknown,
}

/// What a future the session waits for came to, unless the run was stopped meanwhile.
pub(crate) enum Watched<T> {
    Done(T),
    /// The run was cancelled, or the app dropped the session.
    Stopped,
}

/// What comes after a command was answered.
pub(crate) enum Next {
    /// The next command from the app.
    Wait,
    /// This command, which came while a result was held and ended it.
    Serve(DbCommand),
    /// The session ends: its connection closes.
    End,
}

impl Io {
    pub(crate) fn send(&self, event: DbEvent) {
        if let (DbEvent::Failed { .. }, Some(m)) = (&event, &self.manual) {
            m.failed.store(true, Ordering::Relaxed);
        }
        // A closed channel: the app dropped the session, and waits for nothing.
        let _ = self.events.send(event);
    }

    /// Whether the run must stop: it was cancelled, or the app dropped the session.
    pub(crate) fn stopping(&self) -> bool {
        self.alive.strong_count() == 0 || self.mark.asked()
    }

    /// The next command, `None` once the app dropped the session.
    pub(crate) async fn recv(&mut self) -> Option<DbCommand> {
        let cmd = self.rx.recv().await?;
        (self.alive.strong_count() > 0).then_some(cmd)
    }

    /// Starts run `cmd` ([`DbCommand::cancelled_before_start`]): `true` when it was cancelled
    /// before it started, its one answer sent (it must not run).
    pub(crate) fn cancelled_before_start(&self, cmd: &DbCommand) -> bool {
        cmd.cancelled_before_start(&self.mark, &self.events)
    }

    /// The next command, unless the run is stopped first (a cancel while a result is held:
    /// nothing else is sent to say so). `None` once the app dropped the session.
    pub(crate) async fn recv_or_stop(&mut self) -> Option<Watched<DbCommand>> {
        loop {
            if self.stopping() {
                return Some(Watched::Stopped);
            }
            tokio::select! {
                biased;
                () = self.wake.notified() => {}
                cmd = self.rx.recv() => {
                    let cmd = cmd?;
                    return (self.alive.strong_count() > 0).then_some(Watched::Done(cmd));
                }
            }
        }
    }

    /// Waits for `fut` unless the run is stopped first ([`Watched::Stopped`]: `fut` is dropped).
    pub(crate) async fn watched<F: Future>(&self, fut: F) -> Watched<F::Output> {
        if self.stopping() {
            return Watched::Stopped;
        }
        let mut fut = std::pin::pin!(fut);
        loop {
            tokio::select! {
                biased;
                out = &mut fut => return Watched::Done(out),
                () = self.wake.notified() => {
                    if self.stopping() {
                        return Watched::Stopped;
                    }
                }
            }
        }
    }
}

impl Served {
    pub(crate) fn new(
        conn: Conn,
        events: UnboundedSender<DbEvent>,
        rx: UnboundedReceiver<DbCommand>,
        page: usize,
        canceller: &Arc<MssqlCanceller>,
        database: String,
    ) -> Self {
        let io = Io {
            events,
            rx,
            mark: canceller.mark.clone(),
            wake: canceller.wake.clone(),
            alive: Arc::downgrade(canceller),
            page: page.max(1),
            open: false,
            // The session was opened with `SESSION_OPTIONS`, which lift the limit.
            textsize: TextSize::Whole,
            // The session was opened with `SESSION_OPTIONS`, which set it off.
            implicit: Some(false),
            as_opened: true,
            manual: None,
            levels: 0,
            begun_levels: None,
        };
        Self { conn, io, database, read_only: false }
    }

    /// Before statement `sql` of the user's is sent: the session's `TEXTSIZE` is not known from
    /// then on (for the statement's own results too) when `sql` may change it
    /// ([`may_set_textsize`]). Only a statement that names it changes it: a `SET TEXTSIZE` a
    /// procedure runs ends with the procedure (its own results are what it returns, as `LEFT(…)`
    /// would be).
    pub(crate) fn textsize_before(&mut self, sql: &str) {
        if may_set_textsize(sql) {
            self.textsize_now(TextSize::Unknown);
        }
    }

    /// The session's `TEXTSIZE` is `t` now ([`Served::settings_said`]).
    fn textsize_now(&mut self, t: TextSize) {
        self.io.textsize = t;
        self.settings_said();
    }

    /// Whether the session's settings that a session of its own would not share are as a session
    /// opens with: a `TEXTSIZE` that cuts nothing (else values show otherwise) and
    /// `IMPLICIT_TRANSACTIONS` known off (else a read may have opened a transaction the session
    /// says only once its result ended). Said when that changed ([`DbEvent::ValuesAsOpened`]).
    fn settings_said(&mut self) {
        let now = self.io.textsize == TextSize::Whole && self.io.implicit == Some(false);
        if now != self.io.as_opened {
            self.io.as_opened = now;
            self.io.send(DbEvent::ValuesAsOpened(now));
        }
    }

    /// Before statement `sql` of the user's is sent: whether the session's `IMPLICIT_TRANSACTIONS`
    /// is on is not known from then on when `sql` names it, or `ANSI_DEFAULTS` (which sets it),
    /// anywhere (a comment, dynamic SQL).
    pub(crate) fn implicit_before(&mut self, sql: &str) {
        let named = |w: &[u8]| sql.as_bytes().windows(w.len()).any(|x| x.eq_ignore_ascii_case(w));
        if named(b"IMPLICIT_TRANSACTIONS") || named(b"ANSI_DEFAULTS") {
            self.io.implicit = None;
            self.settings_said();
        }
    }

    /// Statement `sql` of the user's ran to its end without an error: when it is `SET
    /// IMPLICIT_TRANSACTIONS ON` or `OFF` alone, that is what the session has.
    pub(crate) fn implicit_after(&mut self, sql: &str) {
        let words: Vec<String> =
            sql.trim().trim_end_matches(';').split_whitespace().map(|w| w.to_ascii_uppercase()).collect();
        if let [set, name, value] = words.as_slice()
            && set == "SET"
            && name == "IMPLICIT_TRANSACTIONS"
            && (value == "ON" || value == "OFF")
        {
            self.io.implicit = Some(value == "ON");
            self.settings_said();
        }
    }

    /// Statement `sql` of the user's ran to its end without an error: when it is `SET TEXTSIZE
    /// n` alone, the session's `TEXTSIZE` is what it set ([`textsize_set`]).
    pub(crate) fn textsize_after(&mut self, sql: &str) {
        if let Some(t) = textsize_set(sql) {
            self.textsize_now(t);
        }
    }

    /// Reports the transaction opening or closing after a statement of run `id` that went well.
    pub(crate) fn tx_after(&mut self, id: u64) {
        let _ = self.conn.take_transaction_events();
        let open = self.conn.in_transaction();
        self.tx_now(id, open, None);
    }

    /// As [`Served::tx_after`], after statement `sql` of the user's: a transaction said open
    /// that it ended without being transaction control of its own (a procedure that commits, a
    /// doomed transaction the server rolled back as the batch ended) is said ended by the
    /// server, as the server reported it.
    pub(crate) fn tx_after_ran(&mut self, id: u64, sql: &str) {
        let events = self.conn.take_transaction_events();
        let open = self.conn.in_transaction();
        let ended = (!datarig_core::sql::risk::mssql::controls_tx(sql)).then(|| ended_as(&events, ServerEnd::Unknown));
        self.tx_now(id, open, ended);
    }

    /// The transaction is `open` now; `ended`: how the server ended it, to be said when it was
    /// said open ([`DbEvent::TxClosedBy`]; a statement failed, or one that is not transaction
    /// control ended it). One the run opened for manual commit is said open only once its statement succeeded
    /// ([`Manual::opening`]): after a failure it is left unsaid, to be rolled back.
    fn tx_now(&mut self, id: u64, open: bool, ended: Option<ServerEnd>) {
        if open == self.io.open {
            return;
        }
        if open
            && let Some(m) = &mut self.io.manual
            && let Some(index) = m.opening
        {
            if m.failed.load(Ordering::Relaxed) {
                return;
            }
            m.opening = None;
            self.io.send(DbEvent::ManualBegun { id, index });
        }
        if !open && let Some(how) = ended {
            self.io.send(DbEvent::TxClosedBy { id, how });
        }
        self.io.open = open;
        self.io.send(DbEvent::Block(open));
        self.io.send(DbEvent::TxOpen(open));
        self.io.levels = u32::from(open);
        if open && let Some(n) = self.io.begun_levels.take() {
            self.levels_now(n);
        }
    }

    /// The open transaction has `n` levels (`@@TRANCOUNT`): said when it changed.
    fn levels_now(&mut self, n: u32) {
        if self.io.open && n > 0 && n != self.io.levels {
            self.io.levels = n;
            self.io.send(DbEvent::TxLevels(n));
        }
    }

    /// After statement `sql` of the user's ran well: how many levels the open transaction has,
    /// asked when `sql` may have changed them. Why the session is lost, when it is.
    pub(crate) async fn levels_after(&mut self, sql: &str) -> Result<(), DbError> {
        if self.io.open && datarig_core::sql::risk::mssql::may_change_levels(sql) {
            let n = query::trancount(&mut self.conn).await?;
            let _ = self.conn.take_transaction_events();
            self.levels_now(u32::try_from(n).unwrap_or(0));
        }
        Ok(())
    }

    /// Stops what the connection runs (its result stream is dropped already): the attention
    /// signal, read to its acknowledgement, then whether a transaction is still open. `None`
    /// when the session is lost, after run `id` was answered with `answer`.
    pub(crate) async fn stop(&mut self, id: u64, answer: &DbError) -> Option<()> {
        match self.halt(id).await {
            Ok(()) => Some(()),
            Err(reason) => self.lost(id, answer.clone(), reason),
        }
    }

    /// [`Served::stop`] without an answer: why the session is lost, when it is (nothing sent).
    pub(crate) async fn halt(&mut self, id: u64) -> Result<(), DbError> {
        self.attend().await?;
        self.settle(id).await
    }

    /// The attention signal, read to its acknowledgement, and nothing asked after it: a session
    /// still planning (`SHOWPLAN_XML`) would answer a question with a plan, so its option goes off
    /// first and [`Served::settle`] comes after. Why the session is lost, when it is.
    pub(crate) async fn attend(&mut self) -> Result<(), DbError> {
        let acknowledged = tokio::time::timeout(CANCEL_ACK_WAIT, self.conn.cancel_query()).await;
        let _ = self.conn.take_transaction_events();
        match acknowledged {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(db_error(&e)),
            Err(_) => Err(DbError::NoAnswer(CANCEL_ACK_WAIT)),
        }
    }

    /// Whether a transaction is still open, as the server says (`@@TRANCOUNT`), said for run `id`
    /// when it changed. Why the session is lost, when it is.
    pub(crate) async fn settle(&mut self, id: u64) -> Result<(), DbError> {
        let n = query::trancount(&mut self.conn).await?;
        let _ = self.conn.take_transaction_events();
        self.tx_now(id, n > 0, None);
        self.levels_now(u32::try_from(n).unwrap_or(0));
        Ok(())
    }

    /// Whether a transaction is open, as last said.
    pub(crate) fn tx_open(&self) -> bool {
        self.io.open
    }

    /// Opens a transaction for manual commit right before statement `index` of run `id`: `BEGIN
    /// TRANSACTION` as a request of its own, which must leave one open
    /// ([`DbError::TxNotOpened`] otherwise, and the statement is not sent). Said open once the
    /// statement succeeded ([`Manual::opening`]). The run's answer when it failed: `Err`, with
    /// what comes next.
    pub(crate) async fn begin(&mut self, id: u64, index: usize) -> Result<(), Next> {
        // Said before it is sent: a cancel or failure while it is answered may leave it open,
        // and what the run opened is rolled back at its end ([`Served::manual_end`]).
        if let Some(m) = &mut self.io.manual {
            (m.opening, m.opened) = (Some(index), Some(index));
        }
        // With the levels it has (two under `IMPLICIT_TRANSACTIONS ON`), in the same round trip.
        let began = async {
            let stream = self.conn.simple_query("BEGIN TRANSACTION SELECT @@TRANCOUNT").await?;
            stream.into_row().await
        };
        let read = match self.io.watched(began).await {
            Watched::Done(Ok(row)) => {
                let n = row.and_then(|r| r.try_get::<i32, _>(0).ok().flatten());
                self.io.begun_levels = n.and_then(|n| u32::try_from(n).ok());
                None
            }
            Watched::Done(Err(e)) => Some(Err(e)),
            Watched::Stopped => Some(Ok(())),
        };
        let answered = match read {
            None => {
                let _ = self.conn.take_transaction_events();
                if !self.conn.in_transaction() {
                    self.io.send(DbEvent::Failed { id, error: DbError::TxNotOpened, cancelled: false });
                    return Err(Next::Wait);
                }
                return Ok(());
            }
            Some(Ok(())) => {
                if let Some(m) = &self.io.manual {
                    m.failed.store(true, Ordering::Relaxed);
                }
                match self.stop(id, &DbError::Cancelled).await {
                    Some(()) => {
                        self.io.send(DbEvent::Failed { id, error: DbError::Cancelled, cancelled: true });
                        Some(())
                    }
                    None => None,
                }
            }
            Some(Err(e)) => self.failed(id, &e, "BEGIN TRANSACTION").await,
        };
        Err(if answered.is_some() { Next::Wait } else { Next::End })
    }

    /// The end of run `id` under manual commit: a transaction it opened is rolled back when the
    /// run failed ([`DbEvent::ManualRolledBack`] when one was still open), then said closed if it
    /// was said open. `Next::End` when the session is lost meanwhile.
    pub(crate) async fn manual_end(&mut self, id: u64, next: Next) -> Next {
        self.io.begun_levels = None;
        let Some(m) = self.io.manual.take() else { return next };
        let (Some(index), true, false) = (m.opened, m.failed.load(Ordering::Relaxed), matches!(next, Next::End)) else {
            return next;
        };
        let sql = "IF @@TRANCOUNT > 0 BEGIN ROLLBACK TRANSACTION SELECT 1 END ELSE SELECT 0";
        match query::one_number(&mut self.conn, sql).await {
            Ok(rolled) => {
                let _ = self.conn.take_transaction_events();
                if rolled == 1 {
                    self.io.send(DbEvent::ManualRolledBack { id, index });
                }
                self.tx_now(id, false, None);
                next
            }
            Err(error) => {
                self.io.send(DbEvent::Lost { error });
                Next::End
            }
        }
    }

    /// `DbCommand::EndTx` (`id`): every level of the open transaction committed (`commit`) or
    /// rolled back, in one batch that answers `@@TRANCOUNT` after. Answered with
    /// [`DbEvent::TxEnded`], or a failure: no transaction open ([`DbError::NoTransaction`],
    /// nothing sent); the server's error, the transaction said rolled back when the server ended
    /// it; the connection ended ([`DbError::CommitUnknown`] for a commit, then the session is
    /// lost).
    pub(crate) async fn end_tx(&mut self, id: u64, commit: bool) -> Next {
        if !self.io.open {
            self.io.send(DbEvent::Failed { id, error: DbError::NoTransaction, cancelled: false });
            return Next::Wait;
        }
        let sql = match commit {
            true => "WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION SELECT @@TRANCOUNT",
            false => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION SELECT @@TRANCOUNT",
        };
        let ended = async { self.conn.simple_query(sql).await?.into_row().await }.await;
        let e = match ended {
            Ok(row) => {
                let _ = self.conn.take_transaction_events();
                let left = row.and_then(|r| r.try_get::<i32, _>(0).ok().flatten());
                if left == Some(0) {
                    let outcome = if commit { TxOutcome::Committed } else { TxOutcome::RolledBack };
                    self.io.send(DbEvent::TxEnded { id, outcome });
                    self.tx_now(id, false, None);
                    return Next::Wait;
                }
                // No answer, or a transaction still open: what is open is asked.
                return match self.settle(id).await {
                    Ok(()) => {
                        self.io.send(DbEvent::Failed { id, error: DbError::NoResult, cancelled: false });
                        Next::Wait
                    }
                    Err(lost) => {
                        let _ = self.lost(id, DbError::NoResult, lost);
                        Next::End
                    }
                };
            }
            Err(e) => e,
        };
        if ends_session(&e) {
            let error = db_error(&e);
            let answer = if commit { DbError::CommitUnknown } else { error.clone() };
            let _ = self.lost(id, answer, error);
            return Next::End;
        }
        let error = db_error(&e);
        match query::trancount(&mut self.conn).await {
            Ok(n) => {
                let _ = self.conn.take_transaction_events();
                self.io.send(DbEvent::Failed { id, error, cancelled: false });
                self.tx_now(id, n > 0, Some(ServerEnd::RolledBack));
                Next::Wait
            }
            Err(lost) => {
                let answer = if commit { DbError::CommitUnknown } else { error };
                let _ = self.lost(id, answer, lost);
                Next::End
            }
        }
    }

    /// Run `id` failed with `e` in statement `sql`. The server's error comes once its response
    /// was read to its end; any other (a value that could not be read) leaves the response
    /// where it stopped, so it is stopped first. Then the server is asked whether a transaction
    /// is still open: it says that it rolled one back on a batch-aborting error only with its
    /// next response. A lock stop is a lock wait only when the session's lock wait, asked in
    /// the same round trip, is a limit of more than 0 ms (not 0, not -1 for none, which a
    /// statement can only have stopped at with a wait of its own) and `sql` cannot have skipped
    /// it ([`may_skip_lock_wait`]). When the error ends the session (the server closed it, or
    /// the connection broke), the session is lost after the run's answer: `None`.
    pub(crate) async fn failed(&mut self, id: u64, e: &tiberius::error::Error, sql: &str) -> Option<()> {
        let mut error = db_error(e);
        if ends_session(e) {
            return self.lost(id, error.clone(), error);
        }
        if !matches!(e, tiberius::error::Error::Server(_)) {
            self.stop(id, &error).await?;
        }
        let before = self.conn.take_transaction_events();
        let open = match error {
            DbError::LockTimeout(_) => match query::trancount_and_wait(&mut self.conn).await {
                Ok((open, wait)) => {
                    if wait <= 0 || may_skip_lock_wait(sql) {
                        error = not_waited(error);
                    }
                    Ok(open)
                }
                Err(lost) => Err(lost),
            },
            _ => query::trancount(&mut self.conn).await,
        };
        // What the failed response said of the transaction, and the next one: a procedure may
        // have committed before it failed; a rollback the failure caused comes with the next.
        let mut events = before;
        events.extend(self.conn.take_transaction_events());
        match open {
            Ok(n) => {
                self.io.send(DbEvent::Failed { id, error, cancelled: false });
                self.tx_now(id, n > 0, Some(ended_as(&events, ServerEnd::RolledBack)));
                self.levels_now(u32::try_from(n).unwrap_or(0));
                Some(())
            }
            Err(lost) => self.lost(id, error, lost),
        }
    }

    /// The run's answer (`answer`; a cancel when it is [`DbError::Cancelled`]), then the session
    /// is lost for `reason`.
    fn lost(&mut self, id: u64, answer: DbError, reason: DbError) -> Option<()> {
        let cancelled = matches!(answer, DbError::Cancelled);
        self.io.send(DbEvent::Failed { id, error: answer, cancelled });
        self.io.send(DbEvent::Lost { error: reason });
        None
    }
}

/// How the server ended a transaction, as the last of `events` that is not a start says
/// (`otherwise` when none says).
fn ended_as(events: &[tiberius::TransactionEvent], otherwise: ServerEnd) -> ServerEnd {
    match events.iter().rev().find(|e| !matches!(e, tiberius::TransactionEvent::Begin)) {
        Some(tiberius::TransactionEvent::Commit) => ServerEnd::Committed,
        Some(tiberius::TransactionEvent::Rollback) => ServerEnd::RolledBack,
        Some(_) => ServerEnd::Unknown,
        None => otherwise,
    }
}

/// Whether statement `sql` may change the session's `TEXTSIZE`: it holds the word anywhere, in
/// any case (a comment, a string run as dynamic SQL), and is not a plain read as the classifier
/// judges it (a read sets nothing: `SELECT @@TEXTSIZE` does not).
pub(crate) fn may_set_textsize(sql: &str) -> bool {
    sql.as_bytes().windows(8).any(|w| w.eq_ignore_ascii_case(b"TEXTSIZE")) && !query::plain_read(sql)
}

/// Whether statement `sql`, stopped by a lock, may have run without the session's lock wait: it
/// names `NOWAIT` or `LOCK_TIMEOUT` anywhere, in any case (a hint, a wait of its own, a
/// comment), or may run code the text does not show (`EXEC`, a procedure's call, a function
/// not built in), whose waits and hints are its own.
pub(crate) fn may_skip_lock_wait(sql: &str) -> bool {
    let names = |word: &str| sql.as_bytes().windows(word.len()).any(|w| w.eq_ignore_ascii_case(word.as_bytes()));
    if ["NOWAIT", "LOCK_TIMEOUT", "EXEC"].into_iter().any(names) {
        return true;
    }
    let r = Classifier::classify_once(crate::engine::spec().language, sql);
    matches!(r.class, Class::Procedural | Class::Unknown) || r.unchecked_call.is_some()
}

/// What `sql` sets when it is `SET TEXTSIZE n` alone (blanks, and a `;` after it at most): no
/// limit for -1 and 2147483647, a limit for any other number (0 and any other negative one give
/// the server's default, 4096 bytes). `None` for any other statement, one with a comment too.
pub(crate) fn textsize_set(sql: &str) -> Option<TextSize> {
    use datarig_core::sql::lexer::{Tok, lex_in};
    let words: Vec<&str> =
        lex_in(sql, crate::engine::spec().language.sql_dialect().expect("SQL Server language is SQL"))
        .into_iter()
        .filter(|t| t.kind != Tok::Whitespace)
        .map(|t| t.text(sql))
        .collect();
    let words = match words.split_last() {
        Some((&";", rest)) => rest,
        _ => &words[..],
    };
    let n: i64 = match words {
        [set, word, n] if set.eq_ignore_ascii_case("SET") && word.eq_ignore_ascii_case("TEXTSIZE") => n.parse().ok()?,
        [set, word, "-", n] if set.eq_ignore_ascii_case("SET") && word.eq_ignore_ascii_case("TEXTSIZE") => {
            n.parse::<i64>().ok().map(|n| -n)?
        }
        _ => return None,
    };
    Some(if n == -1 || n == i64::from(i32::MAX) { TextSize::Whole } else { TextSize::Limited })
}

/// Server errors of this severity or more close the connection.
const FATAL_SEVERITY: u8 = 20;

/// Whether the server closes the connection on an error of severity `class`.
pub(crate) fn fatal(class: u8) -> bool {
    class >= FATAL_SEVERITY
}

/// Whether `e` ends the session: an error the server closes the connection on, or one of the
/// connection itself.
pub(crate) fn ends_session(e: &tiberius::error::Error) -> bool {
    use tiberius::error::Error;
    match e {
        Error::Server(t) => fatal(t.class()),
        Error::Io { .. } | Error::Protocol(_) | Error::Tls(_) | Error::TlsHandshake(_) => true,
        _ => false,
    }
}

/// Serves the commands of a session opened on `conn`, until the app drops it. A metadata
/// session first says what the explorer and completion start with ([`meta::opened`]).
pub(crate) async fn serve(mut s: Served, role: SessionRole) {
    let mut home = String::new();
    if role == SessionRole::Meta {
        let io = &s.io;
        match meta::opened(&mut s.conn, &s.database, |e| io.send(e)).await {
            Ok(h) => home = h,
            Err(error) => {
                io.send(DbEvent::Schemas(Err(error.clone())));
                io.send(DbEvent::Catalog(Err(error.clone())));
                io.send(DbEvent::Keys(Err(error)));
            }
        }
    }
    let mut next = Next::Wait;
    loop {
        let cmd = match std::mem::replace(&mut next, Next::Wait) {
            Next::Serve(cmd) => cmd,
            Next::End => break,
            Next::Wait => match s.io.recv().await {
                Some(cmd) => cmd,
                None => break,
            },
        };
        if cmd.cancelled_before_start(&s.io.mark, &s.io.events) {
            continue;
        }
        next = answer(&mut s, role, &home, cmd).await;
    }
    // The app closed the session.
    let _ = s.conn.close().await;
}

/// Answers one command (a metadata session's in database `home`). A command this session does
/// not serve gets the protocol's "not supported" answer.
async fn answer(s: &mut Served, role: SessionRole, home: &str, cmd: DbCommand) -> Next {
    let (_, cmd) = cmd.unwrap_judged();
    match (role, cmd) {
        (SessionRole::Query, DbCommand::Execute { id, statements, paging, tx, max_rows }) => {
            // Under manual commit: the statements before which a transaction opens when none is.
            let opens: Option<Vec<bool>> = match tx {
                TxRule::Auto => None,
                TxRule::Manual { steps, .. } => Some(steps.iter().map(|s| *s == TxStep::Open).collect()),
            };
            s.io.manual = opens.as_ref().map(|_| Manual::default());
            let next = query::execute(s, id, &statements, paging, max_rows, opens.as_deref()).await;
            s.manual_end(id, next).await
        }
        (SessionRole::Query, DbCommand::EndTx { id, commit }) => s.end_tx(id, commit).await,
        (SessionRole::Query, DbCommand::Resume { id, sql, skip, paging, max_rows }) => {
            query::resume(s, id, &sql, skip, paging, max_rows).await
        }
        // No result is held: an empty last page, and nothing to close.
        (SessionRole::Query, DbCommand::FetchMore { id }) => {
            s.io.send(DbEvent::Page { id, columns: None, rows: Vec::new(), more: false, elapsed: Duration::ZERO });
            Next::Wait
        }
        (SessionRole::Query, DbCommand::ClosePortal { .. }) => Next::Wait,
        (SessionRole::Query, DbCommand::Count { id, sql, limit }) => own::count(s, id, &sql, limit).await,
        (SessionRole::Query, DbCommand::GroupCount { id, sql, limit }) => own::group_count(s, id, &sql, limit).await,
        (SessionRole::Query, DbCommand::Peek { id, sql, max_rows }) => own::peek(s, id, &sql, max_rows).await,
        (SessionRole::Query, DbCommand::Estimate { id, sql }) => own::estimate(s, id, &sql).await,
        (SessionRole::Query, DbCommand::ApplyEdits { id, .. }) if s.read_only => {
            let why = datarig_core::driver::ApplyError::Db(DbError::ReadWriteRefused);
            let result = Err(datarig_core::driver::ApplyFailure { step: None, why });
            s.io.send(DbEvent::Applied { id, result });
            Next::Wait
        }
        (SessionRole::Query, DbCommand::ApplyEdits { id, steps, tx }) => apply::apply(s, id, &steps, tx).await,
        (SessionRole::Query, DbCommand::CheckRepeat { id, sql }) => {
            let result = datarig_core::sql::risk::mssql::repeatable(&sql).map_err(DbError::NotRepeatable);
            s.io.send(DbEvent::RepeatChecked { id, result });
            Next::Wait
        }
        (SessionRole::Query, DbCommand::Export { id, sql, guard, sink, batch }) => {
            own::export(s, id, &sql, guard, sink, batch).await
        }
        (SessionRole::Meta, cmd) if meta::serves(&cmd) => {
            let event = meta::answer(&mut s.conn, home, cmd).await;
            s.io.send(event);
            Next::Wait
        }
        (_, cmd) => {
            s.io.send(cmd.not_supported());
            Next::Wait
        }
    }
}

#[cfg(test)]
mod tests;
