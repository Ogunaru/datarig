//! The *query* connection: the user's statements, one per request in MySQL's text protocol
//! (the client never asks for multi-statements: the app splits scripts itself, `DELIMITER`
//! included), their rows page by page, and what each one did.
//!
//! **Paging without holding anything** (`PagingMode::NoHold`, outside the user's transaction):
//! MySQL has no server-side cursor a client can keep open without keeping its statement running,
//! and a running statement holds the metadata locks it took (a concurrent `ALTER TABLE` waits for
//! them, and every later statement on that table waits behind the `ALTER`). So the last
//! statement of a run runs with `sql_select_limit` at a page and one row more: the server stops
//! the result there, the statement ends, and with it every lock it took; the extra row says that
//! more follow (`DbEvent::Released` comes before such a page). The limit applies to a `SELECT`'s
//! own result only (not to subqueries, `INSERT … SELECT` or stored routines), but it does cut what
//! a top-level `SELECT` does row by row (`INTO OUTFILE`, a stored function that writes): only a
//! plain read gets it, anything else is read to its end. A `LIMIT` of the user's own wins. A result the limit does not stop
//! (`SHOW`, a procedure's, a larger `LIMIT`) is read to its end and only its first page kept. Past
//! the first page the app can only run the statement again (`Resume`: the limit then covers the
//! rows it has too, which are read and dropped). The limit is the session's, set only when the
//! next statement that may return rows needs another one (no round trip in the common case);
//! one the user sets (`SET sql_select_limit`) is kept for the statements it applies to.
//!
//! **Held results** (`PagingMode::Hold`, and every result inside the user's transaction): no
//! limit; the result is read page by page as the app asks (`FetchMore`), and its statement runs
//! (and holds its locks) until it is read to its end. The app reads such a result to its end at
//! once (`Capabilities::reads_held_to_end`), into its own store. One that is not read to its end
//! (the user runs another statement, the app closes it at its spill limit, a cancel) is stopped
//! with `KILL QUERY`, and what the server still sends is read and dropped.
//!
//! **Statements before the last** of a run are read to their end without a limit (as psql and
//! the PostgreSQL driver do: a function or a lock in them takes effect for every row).
//!
//! **Transactions**: sessions run with `autocommit = 1`; the user's `START TRANSACTION`/`BEGIN`
//! opens one, and whether one is open is the server's status flag after every statement
//! (`SERVER_STATUS_IN_TRANS`), never a guess from the text: a statement that commits implicitly
//! (DDL, `LOCK TABLES`, another `BEGIN`, …) ends it, a deadlock rolls it back. After a failure
//! inside a transaction the session asks (`COM_PING`, whose answer has the flags). A statement
//! that ends an open transaction and opens another one (`BEGIN` inside one, `COMMIT AND CHAIN`)
//! is reported as the end of the one and the start of the other.
//!
//! **Manual commit** (`TxRule::Manual`): right before a statement the app flags as one that
//! opens a transaction, while none is open (the status flags, after the statements before it),
//! the session sends `START TRANSACTION` as a request of its own (multi-statements stay off: one
//! round trip more, on the first write of each transaction only) and the statement after it; a
//! statement that commits implicitly (DDL, `LOCK TABLES`, …) gets none, it would end it at once.
//! `autocommit` stays on, so reads after the transaction ends are autocommit again. The
//! transaction is reported (`ManualBegun`, then `Block`) once the statement succeeded; when the
//! run fails or is cancelled in it, it is rolled back at once (`ManualRolledBack`). In a
//! transaction open before the run, a failure undoes only the failed statement (the server's
//! rule; no savepoint is set for the run, which would cost a round trip): the statements of the
//! run before it keep what they did, and the transaction stays open. A deadlock (`1213`) is the
//! server rolling back the whole transaction, and an implicit commit its committing it: said
//! (`TxClosedBy`) before the status flags close the block. A transaction switched inside the run
//! that opened one (an implicit commit, `AND CHAIN`, a procedure) is never rolled back by the
//! session. `EndTx` sends `COMMIT` or `ROLLBACK` (`AND NO CHAIN NO RELEASE`, whatever the
//! session's `completion_type`); a connection that ends meanwhile leaves a commit's outcome
//! unknown. A user's `SET autocommit = 0` is reported
//! (`DbEvent::Autocommit`, from `SERVER_STATUS_AUTOCOMMIT`): every statement then opens a
//! transaction, which the flags show open.
//!
//! **`EXPLAIN ANALYZE`** runs its statement to measure it and keeps nothing: outside the user's
//! transaction it runs in a transaction of its own that is rolled back, inside it under
//! `SAVEPOINT datarig_explain`, rolled back to and released afterwards (before the run answers).
//!
//! **Read-only sessions** (a read-only policy): the server's session is read-only
//! (`transaction_read_only`), which refuses writes while it is on. MySQL lets a statement turn it
//! off (`START TRANSACTION READ WRITE`, `SET SESSION transaction_read_only = OFF`, a procedure or
//! an executable comment that does, then turns it on again): the app refuses everything its
//! read-only policy does not let through before it is sent, and the session refuses it again
//! ([`DbError::ReadWriteRefused`]), with the functions the environment allowed when it connected
//! (`read_only_functions`). After every statement of the user's text, and every read of the
//! app's made from it, before anything else runs on the session, the session holds its mode: one
//! statement sets its read-only on again, only when it is on ([`crate::session::hold_read_only`]).
//! A session that is not read-only any more (that statement fails or is not answered, or the
//! tracked variable says so), or a transaction that is not read-only (the status flags), is
//! rolled back and closed at once ([`DbError::ReadOnlyLost`]). Only an account without write
//! privileges is read-only whatever runs.
//!
//! **Cancel**: `KILL QUERY` of the session's connection from a connection of its own
//! (`session::Killer`), only while a statement of the session is on its way or running (`busy`);
//! a run of several statements also stops before its next one. A kill whose login comes after a
//! new run began is not sent. A kill the server takes is waited for, however long the statement
//! then takes to roll back. MySQL refuses one of a statement that runs as another account
//! (inside a `SQL SECURITY DEFINER` routine), even after a few tries: such a statement that
//! sends nothing runs on to its end whatever the session does (the server does not look at its
//! connection meanwhile), so the session waits for it and says why ([`DbEvent::CancelRefused`]).
//! Where reading on could last forever, the connection is cut instead: a refused statement whose
//! rows keep coming, a kill that cannot be sent or is sent and never answered, a taken one whose
//! rows still keep coming long after. The run ends cancelled, what waited is answered, and the
//! session is lost ([`DbError::CancelNotTaken`], with why). Whether the
//! statement then stops is the server's: one that sends finds the connection gone. A result
//! the session stops itself (a held one) is stopped so too. A kill sent again that never gets
//! its answer while the statement answers may still land on whatever the connection runs next:
//! the statement's answer is read to its end and is the run's, nothing more is sent on the
//! connection, and the session is lost after it ([`CancelFailure::StopPending`]). So too after
//! the user's own kill, written and never answered while the statement ended: nothing is sent
//! after the statement until the kill is answered (an `EXPLAIN ANALYZE`'s rollback neither: the
//! server rolls it back as the connection ends, and no transaction is said open meanwhile).
//!
//! The session reports the sql mode its text is read in when it changes (`DbEvent::Language`),
//! and what the server said of a statement beyond its outcome (`DbEvent::Info`: the id an
//! `INSERT` generated, warnings, the server's own words, result sets it did not keep).

use crate::engine::{Family, Greeting, SessionNames};
use crate::link::{Closed, Link, Next};
use crate::session::{Gate, Killer, Tracked, my_error};
use crate::values::{column_meta, display};
use datarig_core::driver::{
    CancelFailure, CancelMark, Cell, ColumnMeta, DbCommand, DbError, DbEvent, ESTIMATE_LIMIT, Isolation, Outcome,
    OwnSession, PagingMode, PeekedRows, ServerEnd, SessionValues, StatementInfo, TxOutcome, TxRule, TxStep,
};
use datarig_core::engine::ServerFacts;
use datarig_core::sql::dialect::{Dialect, DollarQuotes};
use datarig_core::sql::lexer::mysql::{has_dollar_opener, has_m_bang};
use datarig_core::sql::lexer::{Tok, Token, lex_in};
use datarig_core::sql::risk::mysql::{self as risk, Judge, Judged};
use datarig_core::sql::risk::repeat::NotRepeatable;
use datarig_core::sql::risk::{AllowedFunction, Class, Danger, ReadOnlyContext, Risk};
use futures::future::BoxFuture;
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable;
use mysql_async::{Column, Conn, QueryResult, Row, TextProtocol};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// ER_QUERY_INTERRUPTED: `KILL QUERY` stopped the statement.
const INTERRUPTED: u16 = 1317;

/// ER_NO_SUCH_USER: what the server answers instead of [`INTERRUPTED`] when a `KILL QUERY`
/// lands while it looks up the definer of a `SQL SECURITY DEFINER` routine (the lookup is
/// stopped, and reported as a definer that does not exist).
const NO_SUCH_USER: u16 = 1449;

/// How long a [`NO_SUCH_USER`] after a cancel waits for the server's answer to the run's kill
/// (sent on a connection of its own, it may come after the statement's) before it is taken as
/// the server's error.
const KILL_ANSWER_WAIT: Duration = Duration::from_secs(2);

/// `sql_select_limit`'s value for no limit (its `DEFAULT`).
const NO_LIMIT: u64 = u64::MAX;

/// Rows read per request while a statement before the last, or skipped rows, are read.
const CHUNK: usize = 10_000;

/// The savepoint an `EXPLAIN ANALYZE` inside the user's transaction runs under.
const SAVEPOINT: &str = "datarig_explain";

/// How the session opens a transaction for manual commit.
const START: &str = "START TRANSACTION";

/// How the session ends a transaction itself: never chained nor ending the session, whatever the
/// session's `completion_type`.
const COMMIT: &str = "COMMIT AND NO CHAIN NO RELEASE";
const ROLLBACK: &str = "ROLLBACK AND NO CHAIN NO RELEASE";

/// How the query session runs what it is sent.
pub(crate) struct Settings {
    pub(crate) page_size: usize,
    /// The session is read-only (the server said so when it opened).
    pub(crate) read_only: bool,
    /// The functions that are not built-ins the read-only session lets run
    /// ([`datarig_core::driver::ConnectOptions::read_only_functions`]).
    pub(crate) read_only_functions: Vec<AllowedFunction>,
}

/// What a statement run needs besides the connection.
/// What is known of the connection's own server session ([`DbCommand::ServerSession`]): a
/// proxy may send a handshake id of its own, or pass the server's on, so the id is taken for the
/// server's only once the server listed the connection's marker on it.
fn own_answer(env: &Env<'_>) -> (OwnSession, Option<i64>) {
    own_answer_of(env.own.get().copied(), env.shown.load(Ordering::SeqCst), env.killer.id())
}

/// [`own_answer`] from whether the connection is the server's own (`own`), whether its id `id`
/// is shown for display only (`shown`): direct only when confirmed; the id shown only with the
/// answer not known.
pub(crate) fn own_answer_of(own: Option<bool>, shown: bool, id: u64) -> (OwnSession, Option<i64>) {
    match (own, i64::try_from(id)) {
        (Some(true), Ok(id)) => (OwnSession::Direct { id }, None),
        (Some(false), _) => (OwnSession::NotDirect, None),
        (Some(true), Err(_)) | (None, Err(_)) => (OwnSession::NotKnown, None),
        (None, Ok(id)) => (OwnSession::NotKnown, shown.then_some(id)),
    }
}

/// Answer [`DbCommand::ServerSession`] `request` between runs: what is known, else one read of
/// `CONNECTION_ID()` now (a read of no table, no transaction is opened), only when no
/// transaction is open; asked again later otherwise. The id alone says only that the session
/// is not the server's own (another id than the connection's): the same id stays not known, as
/// a proxy may pass the server's id on.
async fn own_session(conn: &mut Conn, link: &mut Link, env: &Env<'_>, s: &State, request: u64) -> Result<(), Stop> {
    if env.own.get().is_none() && !s.tx.open && !link.tainted() {
        match link.guard(None, conn.query_first::<u64, _>("SELECT CONNECTION_ID()")).await? {
            Ok(Some(id)) => {
                if id != env.killer.id() {
                    let _ = env.own.set(false);
                } else {
                    // The handshake's id: shown for display only, never taken as confirmed.
                    env.shown.store(true, Ordering::SeqCst);
                }
            }
            Err(e) if e.is_fatal() => return Err(Stop::Lost(my_error(&e))),
            Ok(None) | Err(_) => {}
        }
    }
    let (own, shown) = own_answer(env);
    let _ = env.events.send(DbEvent::ServerSession { request, own, shown });
    Ok(())
}

struct Env<'a> {
    events: &'a UnboundedSender<DbEvent>,
    /// Whether the connection is the server's own: confirmed by its marker as the session
    /// opened, or not (its id is not the handshake's), read then or once asked
    /// ([`DbCommand::ServerSession`]).
    own: &'a OnceLock<bool>,
    /// The connection's id is shown for display only ([`own_answer_of`]).
    shown: &'a AtomicBool,
    killer: &'a Killer,
    /// The UI asked to cancel this run: a run of several statements stops
    /// before its next one.
    asked: &'a CancelMark,
    /// A statement of the session is on its way to the server or running there.
    busy: &'a AtomicBool,
    /// The run going on answered with a failure (cleared when a run starts; [`Reply`]).
    failed: &'a AtomicBool,
    page_size: usize,
    read_only: bool,
    /// What a read-only session lets run beyond the built-ins: the functions its environment
    /// allowed when it connected.
    read_only_cx: ReadOnlyContext,
    /// The server's greeting.
    greeting: Greeting,
    /// What the server is, as the session's connection found it (from the same greeting).
    facts: &'a ServerFacts,
    /// The engine the server's version line names, at the version the session's settings are
    /// named for: the reads of the app's own that the server answers from its catalogue (the
    /// allowlist's question) and their bounds (a count's time limit and lock wait, a keyset
    /// export chunk's lock wait) are written as it has them, behind a greeting of either engine.
    names: SessionNames,
}

/// What statements change in the session, as the server confirmed it.
struct State {
    tracked: Tracked,
    /// The dialect and sql mode last reported to the app (`DbEvent::Language`).
    dialect: Dialect,
    /// On which engines' rules the session's text is judged, as its server's facts say.
    judged: Judged,
    /// What the values are read in, as last reported to the app (`DbEvent::SessionValues`).
    values: Option<SessionValues>,
    /// The isolation level as last reported to the app (`DbEvent::Isolation`).
    isolation: Option<Isolation>,
    /// The statement running now may run code of the server's (a procedure, a stored function):
    /// what that code changes in the session (`SET time_zone`, `SET NAMES`, `SET sql_mode`) the
    /// server does not report, so the session asks once it ended ([`after`]).
    routine: bool,
    /// A read-only session sent a statement of the user's text (or a read of the app's made from
    /// it) and has not held its mode since ([`hold_mode`]): it does so before anything else runs
    /// on it.
    unheld: bool,
    /// The statement running now sets the next transaction's own settings, or may set them
    /// ([`sets_next_transaction`]): once it ended the session takes it ([`Tracked::next_once`]).
    sets_next: SetsNext,
    limit: Limit,
    tx: Tx,
    /// The request being served (a run, an `EndTx`, a count), whose id a server's end of the
    /// transaction is said with ([`DbEvent::TxClosedBy`]).
    request: u64,
}

impl State {
    /// How the classifier judges the session's text: its engine's lists (and the other
    /// engine's, when its server's reports name both), in its sql mode. Every judgement of the
    /// session's text goes through it.
    fn judge(&self) -> Judge {
        crate::engine::risk_judge(self.dialect, self.judged)
    }
}

/// `sql_select_limit`: what the session has now (`None`: none), and what the user set
/// themselves (kept for the statements it applies to).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Limit {
    current: Option<u64>,
    user: Option<u64>,
}

/// The user's transaction, as the server's status flags say, and what the UI was last told.
struct Tx {
    open: bool,
    reported: bool,
    /// The session runs with autocommit (`SERVER_STATUS_AUTOCOMMIT`), as last reported.
    autocommit: bool,
    /// The transaction was opened for manual commit right before statement `.1` of run `.0`:
    /// reported (`ManualBegun`) once that statement succeeded.
    opening: Option<(u64, usize)>,
    /// Statement `index` of the run going on opened the transaction for manual commit: when the
    /// run fails, it is rolled back ([`settle`]).
    opened: Option<usize>,
}

impl Default for Tx {
    fn default() -> Self {
        // A session starts with autocommit on (it is set up so).
        Tx { open: false, reported: false, autocommit: true, opening: None, opened: None }
    }
}

/// A `sql_select_limit` value the server reported (`18446744073709551615`: none).
fn limit_value(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok().filter(|n| *n != NO_LIMIT)
}

impl Env<'_> {
    /// Tell the UI whether the user's transaction is open, when that changed (`Block`, then
    /// `TxOpen`: the session has no transaction of its own, so the two agree). `chained`: the
    /// statement ended one transaction and opened another, both said.
    fn report(&self, tx: &mut Tx, chained: bool) {
        // A transaction opened for manual commit is one once its statement succeeded.
        if let Some((id, index)) = tx.opening.take()
            && tx.open
        {
            let _ = self.events.send(DbEvent::ManualBegun { id, index });
        }
        if chained && tx.reported {
            let _ = self.events.send(DbEvent::Block(false));
            let _ = self.events.send(DbEvent::TxOpen(false));
            tx.reported = false;
        }
        if tx.reported != tx.open {
            tx.reported = tx.open;
            let _ = self.events.send(DbEvent::Block(tx.open));
            let _ = self.events.send(DbEvent::TxOpen(tx.open));
        }
    }

    /// Ask the server to stop what the session runs (`KILL QUERY`).
    async fn kill(&self) {
        self.killer.kill_query().await;
    }
}

/// The answer to one run (`Execute`, `Resume`). **Every run ends with exactly one terminal
/// event**, on every path: its first page (`Page` with columns), `Done`, or `Failed` (a cancel is
/// a `Failed` with `cancelled`). Each answer consumes the `Reply`; one dropped unanswered answers
/// with [`DbError::NoResult`] and trips a debug assertion; the run of a session the UI closed
/// answers nothing ([`Reply::closed`]). After a first page, a held result's later failure is the
/// one `Failed` that may still follow ([`Paged`]).
struct Reply<'a> {
    events: &'a UnboundedSender<DbEvent>,
    /// Set when it answers with a failure ([`Env::failed`]).
    failed: &'a AtomicBool,
    id: u64,
    answered: bool,
}

impl<'a> Reply<'a> {
    fn new(events: &'a UnboundedSender<DbEvent>, failed: &'a AtomicBool, id: u64) -> Self {
        Self { events, failed, id, answered: false }
    }

    fn page(mut self, columns: Vec<ColumnMeta>, rows: Vec<Vec<Cell>>, more: bool, elapsed: Duration) -> Paged<'a> {
        self.answered = true;
        let _ = self.events.send(DbEvent::Page { id: self.id, columns: Some(columns), rows, more, elapsed });
        Paged { events: self.events, failed: self.failed, id: self.id }
    }

    fn done(mut self, outcome: Outcome, elapsed: Duration) {
        self.answered = true;
        let _ = self.events.send(DbEvent::Done { id: self.id, outcome, elapsed });
    }

    fn fail(mut self, error: DbError, cancelled: bool) {
        self.answered = true;
        self.failed.store(true, Ordering::SeqCst);
        let _ = self.events.send(DbEvent::Failed { id: self.id, error, cancelled });
    }

    fn fail_with(self, e: &mysql_async::Error) {
        let (error, cancelled) = failure(e);
        self.fail(error, cancelled);
    }

    /// The UI closed the session: the run ends without an event.
    fn closed(mut self) {
        self.answered = true;
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.failed.store(true, Ordering::SeqCst);
            let _ = self.events.send(DbEvent::Failed { id: self.id, error: DbError::NoResult, cancelled: false });
            // Nothing is owed to nobody: the session's task is dropped once its UI is gone (the
            // runtime shutting down mid-run).
            debug_assert!(
                std::thread::panicking() || self.events.is_closed(),
                "run {} ended without a terminal event",
                self.id
            );
        }
    }
}

/// A run answered with its first page: one `Failed` may still follow, nothing else terminal.
struct Paged<'a> {
    events: &'a UnboundedSender<DbEvent>,
    failed: &'a AtomicBool,
    id: u64,
}

impl Paged<'_> {
    fn fail(self, error: DbError, cancelled: bool) {
        self.failed.store(true, Ordering::SeqCst);
        let _ = self.events.send(DbEvent::Failed { id: self.id, error, cancelled });
    }

    /// The cancel stopped it after its first page.
    fn cancelled(self) {
        self.failed.store(true, Ordering::SeqCst);
        let _ = self.events.send(DbEvent::Failed { id: self.id, error: DbError::Cancelled, cancelled: true });
    }
}

/// Why a statement run stopped the session.
enum Stop {
    Closed,
    Lost(DbError),
}

impl From<Closed> for Stop {
    fn from(c: Closed) -> Self {
        match c {
            Closed::Ui => Stop::Closed,
            Closed::CancelNotTaken(why) => Stop::Lost(DbError::CancelNotTaken(why)),
        }
    }
}

/// A run stopped by the session, with its reply when it was not answered yet.
struct Halted<'a> {
    stop: Stop,
    reply: Option<Reply<'a>>,
}

/// `?` for a step of a run: on a stop, hand the unanswered reply (`Some`, or `None` once it was
/// answered) back with it.
macro_rules! halt {
    ($e:expr, $reply:expr) => {
        match $e {
            Ok(v) => v,
            Err(stop) => return Err(Halted { stop: Stop::from(stop), reply: $reply }),
        }
    };
}

/// A client error as the run's failure, and whether it is a cancel (`KILL QUERY`).
fn failure(e: &mysql_async::Error) -> (DbError, bool) {
    match e {
        mysql_async::Error::Server(s) if s.code == INTERRUPTED => (DbError::Cancelled, true),
        e => (my_error(e), false),
    }
}

/// [`failure`] of a statement of the run going on: a definer that "does not exist" after the
/// user asked to cancel this run is the kill landing in the definer's lookup ([`NO_SUCH_USER`])
/// once the server says it took this run's kill (waited for up to [`KILL_ANSWER_WAIT`]), a
/// cancel. Without a kill taken (none asked, refused, not sent, not answered) it is the
/// server's error as it is: a definer really missing stays said.
async fn run_failure(env: &Env<'_>, e: &mysql_async::Error) -> (DbError, bool) {
    use crate::session::{Kill, KillFailure};
    match e {
        mysql_async::Error::Server(s) if s.code == NO_SUCH_USER && env.asked.asked() => {
            let mut kill = env.killer.watch();
            let taken = async {
                loop {
                    match *kill.borrow_and_update() {
                        Kill::Taken(_) => return true,
                        // A refused kill is sent again: its next answer may still take.
                        Kill::Failed(KillFailure::NotSent | KillFailure::NotAnswered) => return false,
                        Kill::None | Kill::Failed(KillFailure::Refused(_)) => {}
                    }
                    if kill.changed().await.is_err() {
                        return false;
                    }
                }
            };
            match tokio::time::timeout(KILL_ANSWER_WAIT, taken).await {
                Ok(true) => (DbError::Cancelled, true),
                _ => failure(e),
            }
        }
        e => failure(e),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn query_loop(
    mut conn: Conn,
    mut link: Link,
    killer: Killer,
    asked: Arc<CancelMark>,
    busy: Arc<AtomicBool>,
    events: UnboundedSender<DbEvent>,
    settings: Settings,
    facts: Arc<ServerFacts>,
    tracked: Tracked,
    select_limit: Option<u64>,
    own: Option<bool>,
    shown: bool,
) {
    let greeting = Greeting::of(&facts);
    let failed = AtomicBool::new(false);
    // Known from the open's own read, else read when first asked.
    let own = own.map_or_else(OnceLock::new, OnceLock::from);
    let shown = AtomicBool::new(shown);
    let env = Env {
        events: &events,
        own: &own,
        shown: &shown,
        killer: &killer,
        asked: &asked,
        busy: &busy,
        failed: &failed,
        page_size: settings.page_size,
        read_only: settings.read_only,
        read_only_cx: ReadOnlyContext { allowed: settings.read_only_functions, ..ReadOnlyContext::default() },
        greeting,
        facts: &facts,
        names: SessionNames::of(&facts),
    };
    let dollar_quotes = crate::engine::dollar_quotes(&facts);
    let dialect = crate::engine::dialect(&greeting, tracked.mode(dollar_quotes));
    let values = tracked.values();
    let isolation = tracked.isolation();
    let autocommit = tracked.autocommit != Some(false);
    // The limit the session set up with is its own, not the user's.
    let tracked = Tracked { select_limit: None, ..tracked };
    let mut s = State {
        tracked,
        dialect,
        judged: facts.judged(),
        values,
        isolation,
        routine: false,
        unheld: false,
        sets_next: SetsNext::No,
        limit: Limit { current: select_limit, user: None },
        // Autocommit as the start-up statements left it (set up on, unless they turned it off).
        tx: Tx { autocommit, ..Tx::default() },
        request: 0,
    };
    let stop = loop {
        // A command of user text comes with the engines whose rules the app judged it on.
        let ((judged, read_in), next) = match link.next().await {
            Next::Command(cmd) => {
                let (on, cmd) = cmd.unwrap_judged();
                (on, Next::Command(cmd))
            }
            next => ((Judged::Own, None), next),
        };
        // Cancelled while it waited its turn: answered, never run.
        if let Next::Command(cmd) = &next
            && cmd.cancelled_before_start(&asked, &events)
        {
            continue;
        }
        // Where the server ends a statement is not known when its reports disagree on dollar
        // quotes: no text that could open one is sent, and the command fails at once.
        if let Next::Command(cmd) = &next
            && dollar_quotes == DollarQuotes::NotKnown
            && user_text(cmd).into_iter().any(has_dollar_opener)
        {
            if let Some(answer) = cmd.unsent(DbError::DollarQuotesUnknown, false) {
                let _ = events.send(answer);
            }
            continue;
        }
        // MariaDB's own executable comments are not read: a session whose server is MariaDB, or
        // may be, sends no text the user wrote that holds the bytes `/*M!`, and the command fails
        // at once.
        if let Next::Command(cmd) = &next
            && s.dialect.engine().spec().risk.refuses_m_bang(s.judged)
            && user_written(cmd).into_iter().any(has_m_bang)
        {
            if let Some(answer) = cmd.unsent(DbError::CommentUnsupported, false) {
                let _ = events.send(answer);
            }
            continue;
        }
        // Judged on fewer engines' rules than the session's server's reports name (the app
        // judged it before the session said so): nothing of it is sent, and the user runs it
        // again, judged anew.
        if let Next::Command(cmd) = &next
            && cmd.carries_user_text()
            && judged_on_fewer(judged, s.judged)
        {
            if let Some(answer) = cmd.unsent(DbError::ReportsChanged, false) {
                let _ = events.send(answer);
            }
            continue;
        }
        // Nor one judged in another dialect whose verdict differs from the session's own (the
        // app judged it on what another session of the profile said).
        if let Next::Command(cmd) = &next
            && cmd.carries_user_text()
            && judged_otherwise(read_in, judged, s.dialect, cmd)
        {
            if let Some(answer) = cmd.unsent(DbError::JudgedOtherwise, false) {
                let _ = events.send(answer);
            }
            continue;
        }
        // A session whose client character set the app does not read as the server does: no
        // text that holds a character outside ASCII is sent, the user's own or one the app wrote
        // (a table's query, a filter, a count, a peek, an export, an edit, …).
        if let Next::Command(cmd) = &next
            && s.dialect.foreign_charset()
            && user_text(cmd).into_iter().any(|sql| !sql.is_ascii())
        {
            let error = DbError::ForeignCharsetText { reconnect: env.read_only };
            if let Some(answer) = cmd.unsent(error, false) {
                let _ = events.send(answer);
            }
            continue;
        }
        // A mode left to hold ([`after`]) is held before a command that sends anything; a run
        // holds it before each of its statements that is not a diagnostic one.
        if s.unheld
            && let Next::Command(cmd) = &next
            && sends_first(cmd)
        {
            let stop = match hold_mode(&mut conn, &mut link, &env, &mut s).await {
                Ok(None) => None,
                Ok(Some(error)) => Some(Stop::Lost(error)),
                Err(closed) => Some(Stop::from(closed)),
            };
            if let Some(stop) = stop {
                if let (Stop::Lost(error), Next::Command(cmd)) = (&stop, next) {
                    unanswered(&events, cmd, error);
                }
                break stop;
            }
        }
        let done = match next {
            Next::Command(DbCommand::Execute { id, statements, paging, tx, max_rows }) => {
                // MySQL has no idle limit for a transaction (`idle_timeout`), nor a read-only
                // transaction that costs no round trip of its own: a `ReadOnly` step runs as it
                // is (a write hidden behind a view's stored function commits by itself).
                let opens: Vec<bool> = match tx {
                    TxRule::Auto => Vec::new(),
                    TxRule::Manual { steps, .. } => steps.iter().map(|step| *step == TxStep::Open).collect(),
                };
                execute(&mut conn, &mut link, &env, &mut s, id, statements, None, paging, &opens, max_rows).await
            }
            Next::Command(DbCommand::Resume { id, sql, skip, paging, max_rows }) => {
                execute(&mut conn, &mut link, &env, &mut s, id, vec![sql], Some(skip), paging, &[], max_rows).await
            }
            // Answered once; a session the UI closed meanwhile answers nothing.
            Next::Command(DbCommand::EndTx { id, commit }) => {
                end_tx(&mut conn, &mut link, &env, &mut s, id, commit).await
            }
            // Answered once; a session the UI closed meanwhile answers nothing.
            Next::Command(DbCommand::Count { id, sql, limit }) => {
                link.serving(&events, id);
                s.request = id;
                killer.clear();
                count(&mut conn, &mut link, &env, &mut s, &sql, limit).await.map(|(result, snapshot)| {
                    let _ = events.send(DbEvent::Counted { id, result, snapshot });
                })
            }
            Next::Command(DbCommand::GroupCount { id, sql, limit }) => {
                link.serving(&events, id);
                s.request = id;
                killer.clear();
                match group::group_count(&mut conn, &mut link, &env, &mut s, &sql, limit).await {
                    Ok((result, snapshot)) => {
                        let _ = events.send(DbEvent::GroupCounted { id, result, snapshot });
                        Ok(())
                    }
                    // Answered with why the session is lost, before it says so.
                    Err(Stop::Lost(error)) => {
                        let error = link.lost_as(error);
                        let _ = events.send(DbEvent::GroupCounted { id, result: Err(error.clone()), snapshot: false });
                        Err(Stop::Lost(error))
                    }
                    Err(stop) => Err(stop),
                }
            }
            Next::Command(DbCommand::Peek { id, sql, max_rows }) => {
                link.serving(&events, id);
                s.request = id;
                killer.clear();
                match peek(&mut conn, &mut link, &env, &mut s, &sql, max_rows).await {
                    Ok(result) => {
                        let _ = events.send(DbEvent::Peeked { id, result });
                        Ok(())
                    }
                    // Answered with why the session is lost, before it says so.
                    Err(Stop::Lost(error)) => {
                        let error = link.lost_as(error);
                        let _ = events.send(DbEvent::Peeked { id, result: Err(error.clone()) });
                        Err(Stop::Lost(error))
                    }
                    Err(stop) => Err(stop),
                }
            }
            Next::Command(DbCommand::Estimate { id, sql }) => {
                link.serving(&events, id);
                s.request = id;
                killer.clear();
                estimate(&mut conn, &mut link, &env, &mut s, &sql).await.map(|result| {
                    let _ = events.send(DbEvent::Estimated { id, result });
                })
            }
            Next::Command(DbCommand::CheckRepeat { id, sql }) => {
                link.serving(&events, id);
                s.request = id;
                killer.clear();
                check_repeat(&mut conn, &mut link, &env, &mut s, &sql).await.map(|result| {
                    let _ = events.send(DbEvent::RepeatChecked { id, result });
                })
            }
            // Answered once, after its last batch; a session the UI closed meanwhile answers
            // nothing, a lost one answers what waited for it.
            Next::Command(DbCommand::Export { id, sql, guard, sink, batch }) => {
                link.serving(&events, id);
                s.request = id;
                export::export(&mut conn, &mut link, &env, &mut s, &sql, guard, sink, batch).await.map(
                    |(result, cancelled)| {
                        let _ = events.send(DbEvent::Exported { id, result, cancelled });
                    },
                )
            }
            // Answered once; a session the UI closed meanwhile answers nothing, a lost one
            // answers before it is said lost.
            Next::Command(DbCommand::ApplyEdits { id, steps, tx }) => {
                apply::apply(&mut conn, &mut link, &env, &mut s, id, &steps, tx).await
            }
            // Nothing is held here (a held result serves its pages where it is read): an empty
            // last page, so the UI never waits for one.
            Next::Command(DbCommand::FetchMore { id }) => {
                let _ = events.send(DbEvent::Page {
                    id,
                    columns: None,
                    rows: Vec::new(),
                    more: false,
                    elapsed: Duration::ZERO,
                });
                Ok(())
            }
            Next::Command(DbCommand::ServerSession { request }) => {
                own_session(&mut conn, &mut link, &env, &s, request).await
            }
            // The monitor has a session of its own.
            Next::Command(
                cmd @ (DbCommand::MonitorTick { .. }
                | DbCommand::MonitorQueryText { .. }
                | DbCommand::MonitorReplication { .. }
                | DbCommand::MonitorAction { .. }
                | DbCommand::MonitorFollowUp { .. }),
            ) => {
                let _ = events.send(cmd.not_supported());
                Ok(())
            }
            Next::Command(_) => Ok(()),
            Next::Closed => Err(Stop::Closed),
            Next::Lost(reason) => Err(Stop::Lost(reason)),
        };
        if let Err(stop) = done {
            break stop;
        }
    };
    match stop {
        Stop::Lost(error) => {
            let error = link.lost_as(error);
            // What waited for the session is answered first: no request is left without one,
            // nor answered twice.
            for c in asked.unanswered(link.take_queued()) {
                unanswered(&events, c, &error);
            }
            let _ = events.send(DbEvent::Lost { error });
        }
        Stop::Closed => crate::session::quit(conn).await,
    }
}

/// The text command `cmd` sends to the server as the user wrote it, or as the app wrote it from
/// the user's (a check of a statement's names, the statements of an Apply); none for a command
/// that sends no such text.
fn user_text(cmd: &DbCommand) -> Vec<&str> {
    match cmd {
        DbCommand::Execute { statements, .. } => statements.iter().map(String::as_str).collect(),
        DbCommand::Resume { sql, .. }
        | DbCommand::Count { sql, .. }
        | DbCommand::GroupCount { sql, .. }
        | DbCommand::Peek { sql, .. }
        | DbCommand::Estimate { sql, .. }
        | DbCommand::CheckRepeat { sql, .. }
        | DbCommand::Export { sql, .. } => vec![sql.as_str()],
        DbCommand::ApplyEdits { steps, .. } => steps.iter().map(|s| s.sql.as_str()).collect(),
        DbCommand::EndTx { .. }
        | DbCommand::FetchMore { .. }
        | DbCommand::ClosePortal { .. }
        | DbCommand::ServerSession { .. }
        | DbCommand::LoadSchemas
        | DbCommand::LoadObjects { .. }
        | DbCommand::LoadRoutines { .. }
        | DbCommand::LoadCatalog
        | DbCommand::LoadKeys
        | DbCommand::LoadDatabases
        | DbCommand::LoadTypeKinds { .. }
        | DbCommand::LoadExtensionFunctions { .. }
        | DbCommand::LoadStructure { .. }
        | DbCommand::LoadTableKeys { .. }
        | DbCommand::LoadDdl { .. }
        | DbCommand::LoadChildren { .. }
        | DbCommand::MonitorTick { .. }
        | DbCommand::MonitorQueryText { .. }
        | DbCommand::MonitorReplication { .. }
        | DbCommand::MonitorAction { .. }
        | DbCommand::MonitorFollowUp { .. } => Vec::new(),
        DbCommand::Judged { command, .. } => user_text(command),
    }
}

/// The text of command `cmd` as the user wrote it: a run's statements, a statement run again for
/// its next page, a statement checked before it is run again. Not the text the app writes around
/// values it quotes itself (an Apply's statements, an edit's checks, an export's and a count's
/// text around a result that ran already, an export's next chunk), nor a command with no text.
fn user_written(cmd: &DbCommand) -> Vec<&str> {
    match cmd {
        DbCommand::Execute { statements, .. } => statements.iter().map(String::as_str).collect(),
        DbCommand::Resume { sql, .. } | DbCommand::CheckRepeat { sql, .. } => vec![sql.as_str()],
        DbCommand::Count { .. }
        | DbCommand::GroupCount { .. }
        | DbCommand::Peek { .. }
        | DbCommand::Estimate { .. }
        | DbCommand::Export { .. }
        | DbCommand::ApplyEdits { .. }
        | DbCommand::EndTx { .. }
        | DbCommand::FetchMore { .. }
        | DbCommand::ClosePortal { .. }
        | DbCommand::ServerSession { .. }
        | DbCommand::LoadSchemas
        | DbCommand::LoadObjects { .. }
        | DbCommand::LoadRoutines { .. }
        | DbCommand::LoadCatalog
        | DbCommand::LoadKeys
        | DbCommand::LoadDatabases
        | DbCommand::LoadTypeKinds { .. }
        | DbCommand::LoadExtensionFunctions { .. }
        | DbCommand::LoadStructure { .. }
        | DbCommand::LoadTableKeys { .. }
        | DbCommand::LoadDdl { .. }
        | DbCommand::LoadChildren { .. }
        | DbCommand::MonitorTick { .. }
        | DbCommand::MonitorQueryText { .. }
        | DbCommand::MonitorReplication { .. }
        | DbCommand::MonitorAction { .. }
        | DbCommand::MonitorFollowUp { .. } => Vec::new(),
        DbCommand::Judged { command, .. } => user_written(command),
    }
}

/// Whether a command judged on the engines of `judged` was judged on fewer than a session
/// judged on `session`.
fn judged_on_fewer(judged: Judged, session: Judged) -> bool {
    match (judged, session) {
        (Judged::Own, Judged::WithSibling) => true,
        (Judged::Own, Judged::Own) | (Judged::WithSibling, _) => false,
    }
}

/// Whether the text of `cmd`, judged on `judged` as read in dialect `read_in` (`None`: not
/// said), gets another verdict in the session's dialect `session`: its risk, or where it runs on
/// a session that commits by hand. The same dialect asks nothing; a text both judge alike is sent.
fn judged_otherwise(read_in: Option<Dialect>, judged: Judged, session: Dialect, cmd: &DbCommand) -> bool {
    let Some(read_in) = read_in.filter(|d| *d != session) else { return false };
    let verdict = |sql: &str, d: Dialect| {
        let mut c = d.engine().spec().risk.new_classifier(datarig_core::sql::dialect::Language::Sql(d), judged);
        (c.classify(sql), c.tx_step(sql))
    };
    user_text(cmd).into_iter().any(|sql| verdict(sql, read_in) != verdict(sql, session))
}

/// Answer a request the session took and did not get to before it was lost (`error`, why): a
/// run fails with it, as a running statement does; a count or a check gets it as its result.
/// Whether command `cmd` sends a statement of its own before any of the user's statements a run
/// sends (each of those holds the session's mode itself, [`statement`]).
fn sends_first(cmd: &DbCommand) -> bool {
    matches!(
        cmd,
        DbCommand::Resume { .. }
            | DbCommand::EndTx { .. }
            | DbCommand::Count { .. }
            | DbCommand::GroupCount { .. }
            | DbCommand::Peek { .. }
            | DbCommand::Estimate { .. }
            | DbCommand::CheckRepeat { .. }
            | DbCommand::Export { .. }
            | DbCommand::ApplyEdits { .. }
            | DbCommand::ServerSession { .. }
    )
}

fn unanswered(events: &UnboundedSender<DbEvent>, c: DbCommand, error: &DbError) {
    let ev = match c {
        DbCommand::Execute { id, .. } | DbCommand::Resume { id, .. } | DbCommand::EndTx { id, .. } => {
            DbEvent::Failed { id, error: error.clone(), cancelled: false }
        }
        DbCommand::Count { id, .. } => DbEvent::Counted { id, result: Err(error.clone()), snapshot: false },
        DbCommand::GroupCount { id, .. } => DbEvent::GroupCounted { id, result: Err(error.clone()), snapshot: false },
        DbCommand::Peek { id, .. } => DbEvent::Peeked { id, result: Err(error.clone()) },
        DbCommand::Estimate { id, .. } => DbEvent::Estimated { id, result: Err(error.clone()) },
        DbCommand::CheckRepeat { id, .. } => DbEvent::RepeatChecked { id, result: Err(error.clone()) },
        DbCommand::Export { id, .. } => DbEvent::Exported { id, result: Err(error.clone()), cancelled: false },
        DbCommand::ApplyEdits { id, .. } => {
            let why = datarig_core::driver::ApplyError::Db(error.clone());
            DbEvent::Applied { id, result: Err(datarig_core::driver::ApplyFailure { step: None, why }) }
        }
        DbCommand::Judged { command, .. } => return unanswered(events, *command, error),
        // Nothing to answer: a page of a result that is gone, a close of one.
        _ => return,
    };
    let _ = events.send(ev);
}

/// Run `statements` (or the one statement of a `Resume` past `skip` rows; `opens`: the ones
/// that open a transaction for manual commit, [`TxRule::Manual`]; `max_rows`: the most rows the
/// last one's result shows); the run ends with exactly one terminal event ([`Reply`]).
#[allow(clippy::too_many_arguments)]
async fn execute(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    id: u64,
    statements: Vec<String>,
    resume: Option<u64>,
    paging: PagingMode,
    opens: &[bool],
    max_rows: Option<u64>,
) -> Result<(), Stop> {
    link.serving(env.events, id);
    s.request = id;
    env.failed.store(false, Ordering::SeqCst);
    let reply = Reply::new(env.events, env.failed, id);
    let ran = run(conn, link, env, s, reply, statements, resume, paging, opens, max_rows).await;
    idle(env, link).await;
    let ran = match ran {
        Ok(()) => settle(conn, link, env, s, id).await,
        Err(halted) => {
            // The connection is gone or runs nothing more: the server rolls back what is open.
            (s.tx.opening, s.tx.opened) = (None, None);
            Err(halted)
        }
    };
    match ran {
        Ok(()) => Ok(()),
        Err(Halted { stop, reply }) => {
            match (&stop, reply) {
                (Stop::Closed, Some(reply)) => reply.closed(),
                // Only a kill gets the connection cut so: the run was cancelled.
                (Stop::Lost(DbError::CancelNotTaken(_)), Some(reply)) => reply.fail(DbError::Cancelled, true),
                // The running statement fails first, then the session reports `Lost`.
                (Stop::Lost(error), Some(reply)) => reply.fail(error.clone(), false),
                // The run was answered already (its first page, or its failure): `halt!` hands
                // the reply back whenever it was not, so nothing more is owed.
                (_, None) => {}
            }
            Err(stop)
        }
    }
}

/// One statement of a run.
#[derive(Clone, Copy)]
struct Step {
    last: bool,
    index: usize,
    start: Instant,
    /// Rows to read and drop before the first page (a `Resume`); 0 for a run.
    skip: u64,
    /// The last statement's result is held ([`PagingMode::Hold`]).
    hold: bool,
    /// It opens a transaction for manual commit when none is open ([`TxRule::Manual`]).
    opens: bool,
    /// The most rows the last statement's result shows (past `skip`), `None`: all. The server
    /// stops it there (`sql_select_limit`), no row past them is read, and the result ends at
    /// that row as if it had no more.
    cap: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
async fn run<'a>(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'a>,
    s: &mut State,
    reply: Reply<'a>,
    statements: Vec<String>,
    resume: Option<u64>,
    paging: PagingMode,
    opens: &[bool],
    max_rows: Option<u64>,
) -> Result<(), Halted<'a>> {
    let n = statements.len();
    if n == 0 {
        reply.done(Outcome::Command(String::new()), Duration::ZERO);
        return Ok(());
    }
    env.killer.clear();
    // A statement run again for the user: what only the server can tell for the allowlist is
    // asked first.
    if resume.is_some()
        && let Err(why) = halt!(asked_server(conn, link, env, s, &statements[0]).await, Some(reply))
    {
        let cancelled = why == DbError::Cancelled;
        reply.fail(why, cancelled);
        return Ok(());
    }
    let mut reply = reply;
    for (i, sql) in statements.iter().enumerate() {
        let step = Step {
            last: i + 1 == n,
            index: i,
            start: Instant::now(),
            skip: resume.unwrap_or(0),
            hold: paging == PagingMode::Hold,
            opens: opens.get(i) == Some(&true),
            // At least one row.
            cap: if i + 1 == n { max_rows.map(|max| max.max(1)) } else { None },
        };
        if n > 1 {
            // Cancelled between two statements: the rest does not run. Nor on a connection that
            // runs nothing more (a kill sent again for the statement before never answered,
            // which only a cancel sends).
            if i > 0 && (env.asked.asked() || link.tainted()) {
                reply.fail(DbError::Cancelled, true);
                return Ok(());
            }
            // The session's client character set became one the app does not read during the
            // run (a statement set it, or code of the server's did): the rest was split and judged
            // before, so none of it is sent.
            if i > 0 && s.dialect.foreign_charset() {
                reply.fail(DbError::CharsetChangedInRun, false);
                return Ok(());
            }
            let _ = env.events.send(DbEvent::Started { id: reply.id, index: i });
        }
        // A transaction opened earlier in the run that a statement of the user's ended (`INSERT;
        // COMMIT; …`): nothing of the run is left to undo; a later write opens a new one.
        if !s.tx.open {
            s.tx.opened = None;
        }
        reply = match statement(conn, link, env, s, reply, sql, step).await? {
            Some((reply, outcome)) => {
                let elapsed = step.start.elapsed();
                let _ = env.events.send(DbEvent::Finished { id: reply.id, index: i, outcome, elapsed });
                reply
            }
            None => return Ok(()),
        };
    }
    // The last statement always answers; a path that forgot is answered by the drop guard.
    drop(reply);
    Ok(())
}

/// What an `EXPLAIN ANALYZE` of a write does when a table it names keeps its changes past a
/// rollback (an engine that is not InnoDB, or a view whose tables are not known).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotUndone {
    /// It is not sent; the run fails saying which tables ([`DbError::NotUndoable`]).
    Refuse,
    /// It runs; what it says of the statement names them ([`StatementInfo::not_undone`]).
    #[allow(dead_code)]
    Warn,
}

/// How this session treats such a statement.
const NOT_UNDONE: NotUndone = NotUndone::Refuse;

/// The tables `sql` names that keep their changes past a rollback, as the server tells
/// (`schema.table (engine)`): base tables of an engine that is not transactional (InnoDB, NDB
/// are), views (whose tables are not known), tables with triggers (`schema.table (trigger)`,
/// whose code may write elsewhere) and tables whose triggers the session may not see (without
/// the `TRIGGER` privilege the data dictionary lists none: `schema.table (triggers not
/// visible)`). A text whose names cannot be read (an executable comment, a text too long to
/// read) gives no list: `None`. The question reads the data dictionary only (no table is opened
/// or locked). Not seen: a session's temporary tables, which the data dictionary does not list.
async fn not_undone(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &State,
    sql: &str,
) -> Result<Option<Vec<String>>, Closed> {
    let Some(names) = risk::named(sql, s.judge()) else { return Ok(None) };
    let ask = not_undone_sql(&names, s.dialect, env.greeting.family());
    env.busy.store(true, Ordering::SeqCst);
    let answer = link.guard(Some(env.killer), conn.query::<String, _>(ask)).await?;
    idle(env, link).await;
    Ok(match answer {
        Ok(tables) => Some(tables),
        // Not known: as one that is not undone.
        Err(e) => Some(vec![format!("? ({})", failure(&e).0.raw())]),
    })
}

/// The question [`not_undone`] asks about `names` (as `risk::mysql::named` gives them), read
/// as [`check_sql`] reads them, of a server of family `f`.
pub(crate) fn not_undone_sql(names: &[String], d: Dialect, f: &dyn Family) -> String {
    let cond = name_condition(names, d);
    // The session's account as the privilege tables write a grantee (`'user'@'host'`); a grant
    // that reaches it otherwise (through a role) is not seen, so the table counts as one whose
    // triggers are not visible. A global grant counts as the server's family says
    // ([`Family::not_undone_global`]).
    let global = f.not_undone_global();
    let me =
        "CONCAT(QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', 1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)))";
    let (bound, hints) = f.own_read_bounds();
    format!(
        "{bound}SELECT {hints}CONCAT(t.TABLE_SCHEMA, '.', t.TABLE_NAME, ' (', COALESCE(t.ENGINE, t.TABLE_TYPE), ')') \
         FROM information_schema.TABLES t WHERE (t.TABLE_TYPE = 'VIEW' \
         OR UPPER(COALESCE(t.ENGINE, '')) NOT IN ('INNODB', 'NDBCLUSTER', 'NDB')) AND ({cond}) \
         UNION SELECT CONCAT(t.TABLE_SCHEMA, '.', t.TABLE_NAME, ' (trigger)') FROM information_schema.TABLES t \
         WHERE EXISTS (SELECT 1 FROM information_schema.TRIGGERS g WHERE g.EVENT_OBJECT_SCHEMA = t.TABLE_SCHEMA \
         AND g.EVENT_OBJECT_TABLE = t.TABLE_NAME) AND ({cond}) \
         UNION SELECT CONCAT(t.TABLE_SCHEMA, '.', t.TABLE_NAME, ' (triggers not visible)') \
         FROM information_schema.TABLES t WHERE t.TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') AND ({cond}) \
         AND NOT EXISTS (SELECT 1 FROM information_schema.USER_PRIVILEGES p \
         WHERE p.GRANTEE = {me} AND p.PRIVILEGE_TYPE = 'TRIGGER'{global}) \
         AND NOT EXISTS (SELECT 1 FROM information_schema.SCHEMA_PRIVILEGES p \
         WHERE p.GRANTEE = {me} AND p.PRIVILEGE_TYPE = 'TRIGGER' AND p.TABLE_SCHEMA = t.TABLE_SCHEMA) \
         AND NOT EXISTS (SELECT 1 FROM information_schema.TABLE_PRIVILEGES p \
         WHERE p.GRANTEE = {me} AND p.PRIVILEGE_TYPE = 'TRIGGER' AND p.TABLE_SCHEMA = t.TABLE_SCHEMA \
         AND p.TABLE_NAME = t.TABLE_NAME) ORDER BY 1 LIMIT 20"
    )
}

/// How an `EXPLAIN ANALYZE` is undone: what goes before it, and after it.
struct Undo {
    before: String,
    after: Vec<String>,
}

impl Undo {
    /// Outside the user's transaction a transaction of its own, rolled back; inside it a
    /// savepoint, rolled back to and released. The row locks the statement took stay with the
    /// user's transaction until it ends (InnoDB keeps them past a rollback to a savepoint).
    fn of(open: bool) -> Self {
        if open {
            Undo {
                before: format!("SAVEPOINT {SAVEPOINT}"),
                after: vec![format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"), format!("RELEASE SAVEPOINT {SAVEPOINT}")],
            }
        } else {
            Undo { before: "START TRANSACTION".to_string(), after: vec!["ROLLBACK".to_string()] }
        }
    }
}

/// What a statement left, read to the point the run answers.
enum Got {
    /// No rows: what its OK packet says.
    Done { outcome: Outcome, info: StatementInfo },
    /// Rows: the first page, whether more follow, and the result's columns.
    Rows { columns: Arc<[Column]>, page: Vec<Vec<Cell>>, more: bool, info: StatementInfo },
}

/// Run one statement of a run. The reply comes back with what the statement did when the run goes
/// on (a statement before the last that succeeded); `None` once the run was answered (its last
/// statement, or a failure).
#[allow(clippy::too_many_arguments)]
async fn statement<'a>(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'a>,
    s: &mut State,
    reply: Reply<'a>,
    sql: &str,
    step: Step,
) -> Result<Option<(Reply<'a>, Outcome)>, Halted<'a>> {
    let risk = risk::classify(sql, s.judge());
    s.routine = runs_server_code(sql, s.dialect, risk.runs_code);
    // A read-only session runs only what the app's read-only policy lets through (the app
    // refuses the rest first), with the functions the environment allowed when it connected:
    // the server's read-only stops writes, not a procedure or an executable comment that turns
    // it off, writes, and turns it on again.
    if env.read_only && (risk.read_write || risk.read_only_in(&env.read_only_cx).is_err()) {
        reply.fail(DbError::ReadWriteRefused, false);
        return Ok(None);
    }
    // A mode left to hold ([`after`]) is held before anything of this statement is sent, unless
    // it is a diagnostic statement, which reads what the one before left and runs nothing else.
    if s.unheld
        && !diagnostic(sql, s.dialect)
        && let Some(error) = halt!(hold_mode(conn, link, env, s).await, Some(reply))
    {
        reply.fail(error.clone(), false);
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    // Manual commit: a transaction for the statement, as a request of its own. Not for one that
    // commits implicitly (it would end it at once) nor for transaction control of the user's.
    if step.opens && !s.tx.open && !risk.implicit_commit && risk.class != Class::Tx {
        if let Err(e) = halt!(link.guard(None, conn.query_drop(START)).await, Some(reply)) {
            return failed(conn, link, env, s, reply, &e, false, false).await;
        }
        s.tracked.update(conn);
        let flags = conn.last_ok_packet().map(|p| p.status_flags());
        if !flags.is_some_and(|f| f.contains(StatusFlags::SERVER_STATUS_IN_TRANS)) {
            // Never run as autocommit what was to be rolled back on asking: nothing is sent.
            reply.fail(DbError::TxNotOpened, false);
            if let Some(error) = halt!(after(conn, link, env, s, START, false, false, true).await, None) {
                return Err(Halted { stop: Stop::Lost(error), reply: None });
            }
            return Ok(None);
        }
        // Its level is the next transaction's, as for any other start.
        s.tracked.transaction_began();
        s.tx.open = true;
        s.tx.opening = Some((reply.id, step.index));
        s.tx.opened = Some(step.index);
        // Cancelled while it opened: the statement is not sent, and the run's end rolls back.
        if env.asked.asked() {
            reply.fail(DbError::Cancelled, true);
            return Ok(None);
        }
    }
    // An `EXPLAIN` whose text could not be read (an executable comment may hold `ANALYZE`, a text
    // too long) is undone and checked as one that runs: its names cannot be read either, so it is
    // not sent.
    let unread = matches!(risk.danger, Some(Danger::ExecutableComment | Danger::TooComplex));
    // MariaDB's `ANALYZE <statement>` too: it runs the statement as `EXPLAIN ANALYZE` does
    // (`ANALYZE TABLE` is maintenance, never undone).
    let measures = explains(sql, s.dialect) || (analyzes(sql, s.dialect) && risk.class != Class::Maintenance);
    let undo = (measures && (risk.rolls_back() || unread)).then(|| Undo::of(s.tx.open));
    // A write measured by `EXPLAIN ANALYZE` is undone by the rollback only on transactional
    // tables: the others are asked about first.
    let mut not_undone_on = Vec::new();
    if undo.is_some() && (risk.rollback_matters() || unread) {
        let found = halt!(not_undone(conn, link, env, s, sql).await, Some(reply));
        // Cancelled while the server was asked: the statement is not sent.
        if env.asked.asked() {
            reply.fail(DbError::Cancelled, true);
            return Ok(None);
        }
        // Names that cannot be read: which tables it would change is not known.
        let Some(found) = found else {
            reply.fail(DbError::NotUndoable(Vec::new()), false);
            return Ok(None);
        };
        not_undone_on = found;
        if !not_undone_on.is_empty() && NOT_UNDONE == NotUndone::Refuse {
            reply.fail(DbError::NotUndoable(not_undone_on), false);
            return Ok(None);
        }
    }
    // The result is held: the user's transaction, a held last statement, a listing the app
    // cannot read on by running it again (`SHOW`, `DESCRIBE`), a locking read (the limit
    // would lock fewer rows than asked, and its next page would lock them again), or a query
    // the limit applies to that is not a plain read ([`pages_plainly`]: the limit would cut
    // what it does, not only what it shows): read to its end.
    let held = step.last
        && (step.hold
            || s.tx.open
            || lists(sql, s.dialect)
            || locking(sql, s.dialect)
            || (limit_applies(sql, s.dialect) && !pages_plainly(&risk, sql, s.dialect)));
    // The limit: a page and one row more (within the result's cap: [`page_want`]), and the rows
    // a `Resume` skips, for a last statement not held; the cap (and the rows skipped) for a held
    // one that has one, so the server reads no row past it either; else the user's own. Never
    // above the user's own; set only before a statement it applies to.
    let wanted = match (step.last && !held, step.cap) {
        (true, cap) => {
            let page = (page_want(env.page_size, cap) as u64).saturating_add(step.skip);
            Some(s.limit.user.map_or(page, |u| u.min(page)))
        }
        (false, Some(cap)) => {
            let all = cap.saturating_add(step.skip);
            Some(s.limit.user.map_or(all, |u| u.min(all)))
        }
        (false, None) => s.limit.user,
    };
    // Not before a statement that reads the outcome of the one before (`ROW_COUNT()`,
    // `FOUND_ROWS()`): the `SET` would be that statement. It then runs under the limit it finds
    // only when that one cuts no row it wants (none, or at least as many).
    let keeps = match (s.limit.current, wanted) {
        (None, _) => true,
        (Some(now), Some(want)) => now >= want,
        (Some(_), None) => false,
    };
    let skip = keeps && reads_outcome(sql, s.dialect);
    // A result with a cap is never read past it: one whose statement keeps a limit that does
    // not stop it there (or none) is not sent.
    if step.cap.is_some() && skip && wanted != s.limit.current && limit_applies(sql, s.dialect) {
        reply.fail(DbError::CappedOutcome, false);
        return Ok(None);
    }
    if limit_applies(sql, s.dialect) && wanted != s.limit.current && !skip {
        let set = format!("SET SESSION sql_select_limit = {}", wanted.map_or("DEFAULT".to_string(), |n| n.to_string()));
        if let Err(e) = halt!(link.guard(None, conn.query_drop(set)).await, Some(reply)) {
            return failed(conn, link, env, s, reply, &e, false, false).await;
        }
        s.tracked.update(conn);
        s.tracked.select_limit = None;
        s.limit.current = wanted;
    }
    // The server stops the result at its cap (or before): once the cap is shown, what is left
    // of it is its end, read rather than stopped.
    let bounded = match step.cap {
        Some(cap) => {
            limit_applies(sql, s.dialect)
                && !own_limit(sql, s.dialect)
                && s.limit.current.is_some_and(|now| now <= cap.saturating_add(step.skip))
        }
        None => false,
    };
    if let Some(u) = &undo
        && let Err(e) = halt!(link.guard(None, conn.query_drop(u.before.clone())).await, Some(reply))
    {
        return failed(conn, link, env, s, reply, &e, false, false).await;
    }
    let was_open = s.tx.open;
    // The result was stopped at its cap ([`stop_result`]): its answer says nothing of the
    // session, which is asked instead.
    let mut stopped = false;
    env.busy.store(true, Ordering::SeqCst);
    // Cancelled while the session set the statement up (its limit, a savepoint), when a cancel
    // only marks the run: the statement is not sent. Asked after `busy`, so a cancel that came
    // later found the statement busy and is sent to the server.
    if env.asked.asked() {
        idle(env, link).await;
        if let Some(u) = &undo {
            halt!(undone(conn, link, u).await, Some(reply));
        }
        reply.fail(DbError::Cancelled, true);
        return Ok(None);
    }
    // Only what is sent may set the next transaction's own settings: a statement refused before
    // it was sent sets nothing.
    s.sets_next = sets_next_transaction(sql, s.dialect, s.judged);
    s.unheld = env.read_only;
    let sent = halt!(link.guard(Some(env.killer), conn.query_iter(sql)).await, Some(reply));
    let mut qr = match sent {
        Ok(qr) => qr,
        Err(e) => {
            idle(env, link).await;
            if let Some(u) = &undo {
                // The session holds its mode before the undo runs.
                if !e.is_fatal()
                    && let Some(error) = halt!(hold_mode(conn, link, env, s).await, Some(reply))
                {
                    reply.fail(error.clone(), false);
                    return Err(Halted { stop: Stop::Lost(error), reply: None });
                }
                halt!(undone(conn, link, u).await, Some(reply));
            }
            return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
        }
    };
    let got = match qr.columns().filter(|c| !c.is_empty()) {
        None => {
            let outcome = outcome_of(sql, s.dialect, qr.affected_rows());
            let mut info = info_of(&qr);
            // A procedure's further result sets (none have rows here, or they would be first).
            match halt!(link.guard(Some(env.killer), rest(&mut qr)).await, Some(reply)) {
                Ok(sets) => info.more_results += sets,
                Err(e) => {
                    drop(qr);
                    return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                }
            }
            Got::Done { outcome, info }
        }
        Some(columns) if !step.last => {
            // A statement before the last: every row, page by page, as its own result.
            let metas: Vec<ColumnMeta> = columns.iter().map(column_meta).collect();
            let mut first = true;
            if s.routine {
                let _ = env.events.send(DbEvent::ValuesNotKnown { id: reply.id });
            }
            loop {
                if env.asked.asked() {
                    halt!(stop_result(&mut qr, link, env).await, Some(reply));
                    drop(qr);
                    if env.read_only {
                        // The session holds its mode before anything else runs on it.
                        idle(env, link).await;
                        reply.fail(DbError::Cancelled, true);
                        if let Some(error) = halt!(after(conn, link, env, s, "", false, true, false).await, None) {
                            return Err(Halted { stop: Stop::Lost(error), reply: None });
                        }
                        return Ok(None);
                    }
                    forget_after_code(env, s);
                    reply.fail(DbError::Cancelled, true);
                    return Ok(None);
                }
                match halt!(link.guard(Some(env.killer), read(&mut qr, &columns, CHUNK)).await, Some(reply)) {
                    Ok((rows, ended)) => {
                        let cols = first.then(|| metas.clone());
                        first = false;
                        let _ = env.events.send(DbEvent::StepRows {
                            id: reply.id,
                            index: step.index,
                            columns: cols,
                            rows,
                            more: !ended,
                        });
                        if ended {
                            break;
                        }
                    }
                    Err(e) => {
                        drop(qr);
                        return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                    }
                }
            }
            let mut info = info_of(&qr);
            match halt!(link.guard(Some(env.killer), rest(&mut qr)).await, Some(reply)) {
                Ok(sets) => info.more_results += sets,
                Err(e) => {
                    drop(qr);
                    return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                }
            }
            Got::Done { outcome: Outcome::Command(command_tag(sql, s.dialect).0), info }
        }
        Some(columns) => {
            // The rows a `Resume` has already, read and dropped.
            let mut left = step.skip;
            while left > 0 {
                let want = usize::try_from(left).unwrap_or(usize::MAX).min(CHUNK);
                match halt!(link.guard(Some(env.killer), read(&mut qr, &columns, want)).await, Some(reply)) {
                    Ok((rows, ended)) => {
                        left = left.saturating_sub(rows.len() as u64);
                        if ended {
                            break;
                        }
                    }
                    Err(e) => {
                        drop(qr);
                        return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                    }
                }
            }
            // The rows the result may still show (its cap).
            let mut cap = step.cap;
            let (mut page, ended) = if left > 0 {
                // The result now ends within them: an empty last page.
                (Vec::new(), true)
            } else {
                match halt!(
                    link.guard(Some(env.killer), read(&mut qr, &columns, page_want(env.page_size, cap))).await,
                    Some(reply)
                ) {
                    Ok(read) => read,
                    Err(e) => {
                        drop(qr);
                        return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                    }
                }
            };
            let more = page.len() > env.page_size;
            let carry = if more { page.pop() } else { None };
            // At the cap the result ends here (the server stopped it there too). Every page
            // shown counts against it, the last one too.
            let spent = spend(&mut cap, page.len());
            let more = more && !spent;
            if held && more {
                // Held: the statement runs on while the app reads it (or its last row is still
                // to come).
                let metas: Vec<ColumnMeta> = columns.iter().map(column_meta).collect();
                if s.routine {
                    let _ = env.events.send(DbEvent::ValuesNotKnown { id: reply.id });
                }
                // The transaction opened for it is open while the app reads the result (said
                // from `START TRANSACTION`'s answer; its end is said once the result ended).
                if s.tx.opening.is_some() {
                    env.report(&mut s.tx, false);
                }
                let paged = reply.page(metas, page, true, step.start.elapsed());
                let id = paged.id;
                let held = match hold(&mut qr, link, env, id, &columns, carry, ended, (cap, bounded)).await {
                    Ok(held) => held,
                    Err(stop) => {
                        // A cancel the server did not take: the run's one failure that follows.
                        if matches!(stop, Stop::Lost(DbError::CancelNotTaken(_))) && env.asked.asked() {
                            paged.cancelled();
                        }
                        return Err(Halted { stop, reply: None });
                    }
                };
                drop(qr);
                return held_ended(conn, link, env, s, paged, held, sql, was_open).await.map(|()| None);
            }
            // Not held: whatever the limit did not stop is read to its end and dropped; but a
            // capped result that no limit of the server's stops is stopped after this page,
            // never read on past its cap (its next page, when it has one, runs it again).
            stopped = !ended && cap.is_some() && !bounded;
            if stopped {
                halt!(stop_result(&mut qr, link, env).await, Some(reply));
                Got::Rows { columns, page, more, info: StatementInfo::default() }
            } else {
                if !ended {
                    match halt!(link.guard(Some(env.killer), drain(&mut qr)).await, Some(reply)) {
                        Ok(_) => {}
                        Err(e) => {
                            drop(qr);
                            return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                        }
                    }
                }
                let mut info = info_of(&qr);
                match halt!(link.guard(Some(env.killer), rest(&mut qr)).await, Some(reply)) {
                    Ok(sets) => info.more_results += sets,
                    Err(e) => {
                        drop(qr);
                        return failed(conn, link, env, s, reply, &e, was_open, risk.implicit_commit).await;
                    }
                }
                Got::Rows { columns, page, more, info }
            }
        }
    };
    drop(qr);
    idle(env, link).await;
    // The session holds its mode before the undo runs (else in [`after`]).
    if undo.is_some()
        && let Some(error) = halt!(hold_mode(conn, link, env, s).await, Some(reply))
    {
        reply.fail(error.clone(), false);
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    let kept = match &undo {
        Some(u) => halt!(undone(conn, link, u).await, Some(reply)),
        None => true,
    };
    // More than one result set: a procedure ran, whatever the text looks like.
    let sets = match &got {
        Got::Done { info, .. } | Got::Rows { info, .. } => info.more_results,
    };
    s.routine |= sets > 0;
    let code_ran = s.routine;
    // What the statement did to the session, before the run answers. An undo that failed on a
    // connection still in use may have left the statement's transaction open: the server is
    // asked (one that runs nothing more is not).
    let ask = was_open || !kept || stopped;
    let ok = kept && !stopped;
    if let Some(error) = halt!(after(conn, link, env, s, sql, risk.implicit_commit, ask, ok).await, Some(reply)) {
        reply.fail(error.clone(), false);
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    let elapsed = step.start.elapsed();
    let mut got = got;
    match &mut got {
        Got::Done { info, .. } | Got::Rows { info, .. } => info.not_undone = not_undone_on,
    }
    match got {
        Got::Done { outcome, info } => {
            send_info(env, reply.id, step.index, &info);
            if step.last {
                reply.done(outcome, elapsed);
                Ok(None)
            } else {
                Ok(Some((reply, outcome)))
            }
        }
        Got::Rows { columns, page, more, info } => {
            send_info(env, reply.id, step.index, &info);
            // Not held: nothing is open past the page.
            if more {
                let _ = env.events.send(DbEvent::Released { id: reply.id });
            }
            if code_ran {
                let _ = env.events.send(DbEvent::ValuesNotKnown { id: reply.id });
            }
            reply.page(columns.iter().map(column_meta).collect(), page, more, elapsed);
            Ok(None)
        }
    }
}

/// A statement failed (`e`): the run says so, and the session asks the server what it left
/// (whether the user's transaction is open: after a failure inside one, or a cancel). A broken
/// connection ends the session (`Lost` after the failure).
#[allow(clippy::too_many_arguments)]
async fn failed<'a>(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'a>,
    s: &mut State,
    reply: Reply<'a>,
    e: &mysql_async::Error,
    was_open: bool,
    implicit_commit: bool,
) -> Result<Option<(Reply<'a>, Outcome)>, Halted<'a>> {
    idle(env, link).await;
    if e.is_fatal() {
        let error = my_error(e);
        reply.fail_with(e);
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    let (error, cancelled) = run_failure(env, e).await;
    reply.fail(error, cancelled);
    // Without autocommit the failed statement may have opened a transaction: asked too.
    let ask = was_open || cancelled || !s.tx.autocommit;
    if let Some(error) = halt!(after(conn, link, env, s, "", implicit_commit, ask, false).await, None) {
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    Ok(None)
}

/// What a statement (`sql`; `ok`: it succeeded, and its answer says what it left: not an
/// `EXPLAIN ANALYZE` whose undo was cut off) left in the session, as the server says: the
/// session state it reports (the sql mode, read-only, a `sql_select_limit` the user set), and
/// whether the user's transaction is open (the status flags of the statement's answer, or, after
/// a failure when one may be open (`ask`), of a `COM_PING`). The UI is told what changed. On a
/// read-only session that is not read-only any more, the transaction is rolled back and the
/// error that ends the session comes back.
#[allow(clippy::too_many_arguments)]
async fn after(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
    implicit_commit: bool,
    ask: bool,
    ok: bool,
) -> Result<Option<DbError>, Closed> {
    let mut status = if ok { conn.last_ok_packet().map(|p| p.status_flags()) } else { None };
    if ok {
        s.tracked.update(conn);
    }
    // First of all a read-only session holds its mode after a statement of the user's text. One
    // that left diagnostics (warnings, an error) keeps them for a diagnostic statement, which a
    // statement of the session's own would clear: the mode is then held right before the
    // session's next statement that is not a diagnostic one ([`diagnostic`]).
    let diagnostics = !ok || conn.last_ok_packet().is_some_and(|p| p.warnings() > 0);
    if !diagnostics && let Some(error) = hold_mode(conn, link, env, s).await? {
        return Ok(Some(error));
    }
    // Code of the server's that the statement ran (a procedure, a stored function) may have
    // changed the session without the server reporting it: asked, whether it succeeded or not.
    // A connection that runs nothing more is not asked: what the statement did is answered all
    // the same, and the session ends after it.
    let routine = std::mem::take(&mut s.routine);
    let sets_next = std::mem::take(&mut s.sets_next);
    if routine && link.tainted() {
        s.tracked.forget_values();
    } else if routine {
        let asked: Option<crate::session::AskedValues> =
            match link.guard(None, conn.query_first(crate::session::ASK_VALUES)).await? {
                Ok(row) => row,
                Err(e) if e.is_fatal() => return Ok(Some(my_error(&e))),
                Err(_) => None,
            };
        match asked {
            Some(row) => s.tracked.set_asked(row),
            // Not known: the app refuses what depends on them until the session says.
            None => s.tracked.forget_values(),
        }
    } else if (!ok || !s.tracked.client_reported) && crate::session::may_set_client_charset(sql) {
        // A statement that may have set the client's character set, which the server (or a
        // proxy in front of it) did not report, or that failed (it may have set it before it
        // did): asked. Not known: foreign ([`Tracked::mode`]).
        let asked: Option<String> = if link.tainted() {
            None
        } else {
            match link.guard(None, conn.query_first(crate::session::ASK_CLIENT_CHARSET)).await? {
                Ok(row) => row,
                Err(e) if e.is_fatal() => return Ok(Some(my_error(&e))),
                Err(_) => None,
            }
        };
        s.tracked.client_charset = Some(asked.unwrap_or_else(|| SessionValues::UNKNOWN.to_string()));
    }
    if status.is_none() && (ask || !ok) && (s.tx.open || ask) && !link.tainted() {
        status = match link.guard(None, conn.ping()).await? {
            Ok(()) => conn.last_ok_packet().map(|p| p.status_flags()),
            Err(_) => None,
        };
    }
    // A limit the user set (the session's own are taken where they are set).
    if let Some(v) = s.tracked.select_limit.take() {
        let limit = limit_value(&v);
        s.limit = Limit { current: limit, user: limit };
    }
    let dialect = crate::engine::dialect(&env.greeting, s.tracked.mode(crate::engine::dollar_quotes(env.facts)));
    if dialect != s.dialect {
        s.dialect = dialect;
        let _ = env.events.send(DbEvent::Language(crate::engine::derive(env.facts, &s.tracked).language));
    }
    let values = s.tracked.values();
    if values.is_some() && values != s.values {
        s.values = values.clone();
        if let Some(v) = values {
            let _ = env.events.send(DbEvent::SessionValues(v));
        }
    }
    if let Some(st) = status {
        let open = st.contains(StatusFlags::SERVER_STATUS_IN_TRANS);
        let was_open = s.tx.open;
        let switches = ok && (implicit_commit || chains(sql, s.dialect));
        let chained = was_open && open && switches;
        // The transaction the run opened is not the one open any more, or may not be (a
        // procedure that commits and starts another): the run's end never rolls back what is
        // open now (committed work, the user's own block).
        if ok && was_open && (switches || routine) {
            s.tx.opened = None;
        }
        if switches {
            s.tx.opening = None;
        }
        // The server ended the transaction the UI knows open: a statement committed it
        // implicitly, or a failure rolled all of it back (a deadlock).
        if s.tx.reported && was_open && (!open || chained) {
            // A statement that commits implicitly does so before it runs: failed or not, what the
            // transaction did was kept. A procedure that failed may have committed it itself.
            let how = match (ok, open) {
                (_, _) if implicit_commit => Some(ServerEnd::Committed),
                (false, false) if routine => Some(ServerEnd::Unknown),
                (false, false) => Some(ServerEnd::RolledBack),
                _ => None,
            };
            if let Some(how) = how {
                let _ = env.events.send(DbEvent::TxClosedBy { id: s.request, how });
            }
        }
        // The level of the transaction open now is the one it started in, whatever the session's
        // is set to meanwhile; the next one starts in the session's (or the one `SET
        // TRANSACTION` without `SESSION` set for it). `COMMIT AND CHAIN` starts the next one in
        // the level of the one it ended.
        if !(chained && chains(sql, s.dialect)) {
            if was_open && (!open || chained) {
                s.tracked.transaction_ended();
            }
            if open && (!was_open || chained) {
                s.tracked.transaction_began();
            }
        }
        s.tx.open = open;
        // A transaction started or ended (a `COMMIT` or `ROLLBACK` with none open too): the
        // settings the next one had of its own were used up or cleared.
        if open != was_open || switches || (ok && begins_or_ends(sql, s.dialect)) {
            s.tracked.next_once = false;
        }
        let autocommit = st.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT);
        if autocommit != s.tx.autocommit {
            s.tx.autocommit = autocommit;
            let _ = env.events.send(DbEvent::Autocommit(autocommit));
        }
        // A transaction opened for the run, which failed in it before it was reported, is never
        // reported: it is rolled back once the run ends ([`settle`]).
        if s.tx.opening.is_none() || !env.failed.load(Ordering::SeqCst) {
            env.report(&mut s.tx, chained);
        }
    }
    // Code of the server's may have changed the session's level, or ended the transaction and
    // started another, without a report: not known until the server reports the level again.
    if routine {
        s.tracked.isolation_after_code(s.tx.open);
    }
    // The statement set the next transaction's own settings, or may have: its level is not
    // known until a transaction starts or ends.
    if sets_next == SetsNext::Maybe || (ok && sets_next == SetsNext::Yes) {
        s.tracked.next_once = true;
    }
    report_isolation(env, s);
    let writable = status.is_some_and(|st| {
        st.contains(StatusFlags::SERVER_STATUS_IN_TRANS) && !st.contains(StatusFlags::SERVER_STATUS_IN_TRANS_READONLY)
    });
    if env.read_only && (s.tracked.read_only == Some(false) || writable) {
        let _ = link.guard(None, conn.query_drop("ROLLBACK")).await?;
        return Ok(Some(DbError::ReadOnlyLost));
    }
    Ok(None)
}

/// On a read-only session that sent a statement of the user's text (or a read of the app's made
/// from it) since it last held its mode ([`State::unheld`]): one statement sets its read-only on
/// again, only when it is on ([`crate::session::hold_read_only`]). When it fails or is not
/// answered, the session is not read-only any more: rolled back, and the error that ends the
/// session comes back. A connection that runs nothing more sends nothing: the session ends after
/// what it answers.
async fn hold_mode(conn: &mut Conn, link: &mut Link, env: &Env<'_>, s: &mut State) -> Result<Option<DbError>, Closed> {
    if !std::mem::take(&mut s.unheld) || link.tainted() {
        return Ok(None);
    }
    let hold = crate::session::hold_read_only(&env.names);
    match link.guard(None, conn.query_drop(hold)).await? {
        Ok(()) => {
            s.tracked.update(conn);
            Ok(None)
        }
        Err(e) if e.is_fatal() => Ok(Some(my_error(&e))),
        Err(_) => {
            let _ = link.guard(None, conn.query_drop("ROLLBACK")).await?;
            Ok(Some(DbError::ReadOnlyLost))
        }
    }
}

/// After run `id`: a run that failed or was cancelled in the transaction a statement of it opened
/// for manual commit ([`Tx::opened`]) rolls that transaction back (`ROLLBACK`, then
/// [`DbEvent::ManualRolledBack`] and the state): nothing the run did in it is kept. A
/// transaction the server ended already (a deadlock) is not rolled back again, and one on a
/// connection that runs nothing more is rolled back by the server as the connection ends.
async fn settle<'a>(conn: &mut Conn, link: &mut Link, env: &Env<'a>, s: &mut State, id: u64) -> Result<(), Halted<'a>> {
    s.tx.opening = None;
    let Some(index) = s.tx.opened.take() else { return Ok(()) };
    if !env.failed.load(Ordering::SeqCst) || !s.tx.open || link.tainted() {
        return Ok(());
    }
    let error = match halt!(link.guard(None, conn.query_drop(ROLLBACK)).await, None) {
        Ok(()) => {
            let _ = env.events.send(DbEvent::ManualRolledBack { id, index });
            halt!(after(conn, link, env, s, ROLLBACK, false, false, true).await, None)
        }
        Err(e) if e.is_fatal() => Some(my_error(&e)),
        Err(_) => {
            // Refused: the transaction may still be open, with what the run did in it. Said as
            // the one opened for manual commit (`ManualBegun` first), never as the user's.
            if !s.tx.reported {
                s.tx.opening = Some((id, index));
                env.failed.store(false, Ordering::SeqCst);
            }
            halt!(after(conn, link, env, s, "", false, true, false).await, None)
        }
    };
    match error {
        Some(error) => Err(Halted { stop: Stop::Lost(error), reply: None }),
        None => Ok(()),
    }
}

/// End the user's transaction (`DbCommand::EndTx` `id`; one the user opened, or the session for
/// manual commit): `COMMIT` (`commit`) or `ROLLBACK` as a request of its own, answered with
/// exactly one `TxEnded` or `Failed`, then the state from the answer's status flags. With none
/// open, nothing is sent ([`DbError::NoTransaction`]). A connection that ends meanwhile leaves a
/// commit's outcome unknown ([`DbError::CommitUnknown`]), and the session is lost after it.
async fn end_tx(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    id: u64,
    commit: bool,
) -> Result<(), Stop> {
    if !s.tx.open {
        let _ = env.events.send(DbEvent::Failed { id, error: DbError::NoTransaction, cancelled: false });
        return Ok(());
    }
    s.request = id;
    let sql = if commit { COMMIT } else { ROLLBACK };
    let unknown = |e: &mysql_async::Error| if commit { DbError::CommitUnknown } else { my_error(e) };
    let error = match link.guard(None, conn.query_drop(sql)).await? {
        Ok(()) => {
            let outcome = if commit { TxOutcome::Committed } else { TxOutcome::RolledBack };
            let _ = env.events.send(DbEvent::TxEnded { id, outcome });
            after(conn, link, env, s, sql, false, false, true).await?
        }
        Err(e) if e.is_fatal() => {
            let _ = env.events.send(DbEvent::Failed { id, error: unknown(&e), cancelled: false });
            Some(my_error(&e))
        }
        // Refused: the server says what it left. A connection that does not answer that leaves
        // a commit's outcome unknown.
        Err(e) => match link.guard(None, conn.ping()).await? {
            Ok(()) => {
                let _ = env.events.send(DbEvent::Failed { id, error: my_error(&e), cancelled: false });
                let open = conn
                    .last_ok_packet()
                    .is_some_and(|p| p.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS));
                if !open && s.tx.reported {
                    let _ = env.events.send(DbEvent::TxClosedBy { id, how: ServerEnd::RolledBack });
                }
                after(conn, link, env, s, "", false, false, true).await?
            }
            Err(dead) => {
                let _ = env.events.send(DbEvent::Failed { id, error: unknown(&e), cancelled: false });
                Some(my_error(&dead))
            }
        },
    };
    match error {
        Some(error) => Err(Stop::Lost(error)),
        None => Ok(()),
    }
}

/// Undo an `EXPLAIN ANALYZE` ([`Undo`]): whether it was. A failure is not reported: only a
/// broken connection (or one that runs nothing more, [`Link::taint`]) gets here, and the server
/// rolls back the transaction of a connection that ends.
async fn undone(conn: &mut Conn, link: &mut Link, undo: &Undo) -> Result<bool, Closed> {
    for sql in &undo.after {
        if link.guard(None, conn.query_drop(sql.clone())).await?.is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The session's statement ended ([`Killer::idle`]): a kill of the user's sent for it that never
/// got its answer may still be carried out, on whatever the connection runs next, so it runs
/// nothing more ([`Link::taint`]).
async fn idle(env: &Env<'_>, link: &mut Link) {
    if !env.killer.idle(env.busy).await {
        link.taint(DbError::CancelNotTaken(crate::session::kill_pending()));
    }
}

/// How a held result ended ([`hold`]).
struct Held {
    /// It was stopped before its end (closed, or another command came).
    stopped: bool,
    /// Reading it failed (after its first page: the run's one `Failed` that may follow).
    failed: Option<mysql_async::Error>,
    /// What the server said of it, once it ended.
    info: StatementInfo,
    /// Commands that came meanwhile, to process next in their order.
    waiting: Vec<DbCommand>,
}

/// A held result: its first page was the answer; the next pages go to the app as it asks
/// (`FetchMore`) until the result ends, `ClosePortal` closes it, or another command comes (it is
/// processed next); a result stopped before its end is stopped on the server (`KILL QUERY`) and
/// read to its end. Counts and checks that come meanwhile wait for it; when the session stops
/// meanwhile, they are put back in line, to be answered. `cap`: the rows the result may still
/// show (`None`: all); the pages stay within them, and the result ends once they are shown
/// (read to its end when the server stopped it there, `bounded`, else stopped).
#[allow(clippy::too_many_arguments)]
async fn hold(
    qr: &mut QueryResult<'_, 'static, TextProtocol>,
    link: &mut Link,
    env: &Env<'_>,
    id: u64,
    columns: &[Column],
    carry: Option<Vec<Cell>>,
    ended: bool,
    (cap, bounded): (Option<u64>, bool),
) -> Result<Held, Stop> {
    let mut held = Held { stopped: false, failed: None, info: StatementInfo::default(), waiting: Vec::new() };
    let gate = Gate::new();
    let mut refusal = link.refusal(env.killer, &gate);
    let out = hold_on(qr, link, env, id, columns, carry, ended, (cap, bounded), &mut held, &mut refusal).await;
    drop(refusal);
    // Nothing sent again for this statement reaches the next one (see [`Link::guard`]).
    // An unclean gate after the result ended: the result is the run's all the same, and the
    // session is lost after it.
    if !gate.close().await && out.is_ok() {
        link.taint(DbError::CancelNotTaken(crate::session::kill_pending()));
    }
    match out {
        Ok(()) => Ok(held),
        Err(stop) => {
            link.requeue_all(std::mem::take(&mut held.waiting));
            Err(stop)
        }
    }
}

/// [`hold`], into `held`.
#[allow(clippy::too_many_arguments)]
async fn hold_on(
    qr: &mut QueryResult<'_, 'static, TextProtocol>,
    link: &mut Link,
    env: &Env<'_>,
    id: u64,
    columns: &[Column],
    mut carry: Option<Vec<Cell>>,
    mut ended: bool,
    (mut cap, bounded): (Option<u64>, bool),
    held: &mut Held,
    refusal: &mut BoxFuture<'static, CancelFailure>,
) -> Result<(), Stop> {
    let page_size = env.page_size;
    let mut more = true;
    while more {
        let runs = held.waiting.iter().filter(|c| c.starts_run()).count() as u64;
        // A cancel the server refused, or that was not sent, while the app had not asked for
        // the next page yet: cut as a request would be ([`Link::refusal`]).
        let next = tokio::select! {
            biased;
            next = link.next_command() => next,
            why = &mut *refusal => {
                link.cut();
                return Err(Stop::Lost(DbError::CancelNotTaken(why)));
            }
            // What waits for this result is cancelled, wherever it is in line: answered now, as
            // its turn may never come while the result stays open; it ends without another
            // answer when its turn comes. The result goes on.
            () = env.asked.next_asked(runs), if runs > 0 => {
                env.asked.answer_ahead(&held.waiting, env.events);
                continue;
            }
        };
        // A command that waits keeps the engines it was judged on (checked when its turn
        // comes); what it is decides what happens here.
        let (judged, next) = match next {
            Next::Command(DbCommand::Judged { judged, dialect, command }) => {
                (Some((judged, dialect)), Next::Command(*command))
            }
            next => (None, next),
        };
        let kept = |command: DbCommand| match judged {
            Some((judged, dialect)) => DbCommand::Judged { judged, dialect, command: Box::new(command) },
            None => command,
        };
        match next {
            Next::Command(DbCommand::FetchMore { id: fid }) if fid == id => {
                let t0 = Instant::now();
                let want = page_want(page_size, cap) - usize::from(carry.is_some());
                // Nothing to read once the carried-over row is all the cap still lets the page
                // have.
                let (rows, end) = if ended || want == 0 {
                    (Vec::new(), ended)
                } else {
                    match link.guard(Some(env.killer), read(qr, columns, want)).await? {
                        Ok(read) => read,
                        Err(e) => {
                            held.failed = Some(e);
                            return Ok(());
                        }
                    }
                };
                ended |= end;
                let mut rows: Vec<Vec<Cell>> = carry.take().into_iter().chain(rows).collect();
                more = rows.len() > page_size;
                if more {
                    carry = rows.pop();
                }
                // Every page counts against the cap, the last one too: at the cap the result
                // ends where the server stopped it, its end read below.
                let spent = spend(&mut cap, rows.len());
                more = more && !spent;
                let _ = env.events.send(DbEvent::Page { id, columns: None, rows, more, elapsed: t0.elapsed() });
            }
            // The app closes it (its spill limit, idle): it ends like a finished one.
            Next::Command(DbCommand::ClosePortal { id: cid }) if cid == id => break,
            // Refused at once: it would wait here until the result ended, its time limit not begun.
            // It is a run all the same, whose number must be used up in its place: behind a
            // command that waits, it takes its turn.
            Next::Command(DbCommand::Estimate { id: cid, .. }) if held.waiting.is_empty() => {
                let error = if env.asked.begin() { DbError::Cancelled } else { DbError::NotSupported };
                let _ = env.events.send(DbEvent::Estimated { id: cid, result: Err(error) });
            }
            // So is a peek: it would wait unseen until the result ended (nothing is queued, nor
            // is the result stopped for it). Behind a command that waits, it takes its turn.
            Next::Command(DbCommand::Peek { id: cid, .. }) if held.waiting.is_empty() => {
                let error = if env.asked.begin() { DbError::Cancelled } else { DbError::ResultHeld };
                let _ = env.events.send(DbEvent::Peeked { id: cid, result: Err(error) });
            }
            Next::Command(
                c @ (DbCommand::Count { .. }
                | DbCommand::GroupCount { .. }
                | DbCommand::Peek { .. }
                | DbCommand::Estimate { .. }
                | DbCommand::CheckRepeat { .. }),
            ) => held.waiting.push(kept(c)),
            // Answered from what is known (nothing is sent while the result is read): it goes on.
            Next::Command(DbCommand::ServerSession { request }) => {
                let (own, shown) = own_answer(env);
                let _ = env.events.send(DbEvent::ServerSession { request, own, shown });
            }
            Next::Command(DbCommand::FetchMore { .. } | DbCommand::ClosePortal { .. }) => {}
            // Behind what waited already: commands run in the order they were sent, which the
            // numbers of a session's runs rely on.
            Next::Command(other) => {
                held.waiting.push(kept(other));
                break;
            }
            Next::Closed => {
                let _ = tokio::time::timeout(Duration::from_secs(2), env.kill()).await;
                // Not read to its end in the background, whatever became of the kill.
                link.cut();
                return Err(Stop::Closed);
            }
            Next::Lost(reason) => return Err(Stop::Lost(reason)),
        }
    }
    if !ended && bounded && cap == Some(0) {
        // At its cap, where the server stopped it: only its end is left to read.
        match link.guard(Some(env.killer), drain(qr)).await? {
            Ok(_) => ended = true,
            Err(e) => {
                held.failed = Some(e);
                return Ok(());
            }
        }
    }
    held.stopped = !ended;
    if held.stopped {
        stop_result(qr, link, env).await?;
        return Ok(());
    }
    held.info = info_of(qr);
    match link.guard(Some(env.killer), rest(qr)).await? {
        Ok(sets) => held.info.more_results += sets,
        Err(e) => held.failed = Some(e),
    }
    Ok(())
}

/// What a held result ([`Held`]) leaves: its failure or what the server said of it, the
/// session's state, and the commands that waited for it.
#[allow(clippy::too_many_arguments)]
async fn held_ended<'a>(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'a>,
    s: &mut State,
    paged: Paged<'a>,
    held: Held,
    sql: &str,
    was_open: bool,
) -> Result<(), Halted<'a>> {
    idle(env, link).await;
    let id = paged.id;
    let ok = held.failed.is_none() && !held.stopped;
    if let Some(e) = &held.failed {
        let (error, cancelled) = run_failure(env, e).await;
        paged.fail(error, cancelled);
        if e.is_fatal() {
            return Err(Halted { stop: Stop::Lost(my_error(e)), reply: None });
        }
    } else if !held.stopped {
        send_info(env, id, 0, &held.info);
    }
    s.routine |= held.info.more_results > 0;
    if let Some(error) = halt!(after(conn, link, env, s, sql, false, !ok || was_open, ok).await, None) {
        return Err(Halted { stop: Stop::Lost(error), reply: None });
    }
    link.requeue_all(held.waiting);
    Ok(())
}

/// Stop a result before its end: `KILL QUERY`, then read and drop what the server still sends
/// (its rows up to where it stopped, and the error that says so). A kill that does not take
/// cuts the connection instead ([`Link::guard`]).
async fn stop_result(
    qr: &mut QueryResult<'_, 'static, TextProtocol>,
    link: &mut Link,
    env: &Env<'_>,
) -> Result<(), Closed> {
    env.killer.clear();
    env.kill().await;
    link.guard(Some(env.killer), async {
        loop {
            match qr.next().await {
                Ok(Some(_)) => {}
                Ok(None) if qr.is_empty() => return,
                Ok(None) => {}
                Err(_) => return,
            }
        }
    })
    .await?;
    Ok(())
}

/// Rows to read for the next page: one more than a page, so a result that fits in one page is
/// known to have ended; but when the result may show no more than `left` rows (`Some`) and they
/// fit in a page, exactly those: no row past them is read.
fn page_want(page_size: usize, left: Option<u64>) -> usize {
    match left {
        Some(left) if left <= page_size as u64 => left as usize,
        _ => page_size + 1,
    }
}

/// Count a page of `shown` rows against the rows the result may still show; `true` once none
/// are left (the result ends there).
fn spend(left: &mut Option<u64>, shown: usize) -> bool {
    match left {
        Some(left) => {
            *left = left.saturating_sub(shown as u64);
            *left == 0
        }
        None => false,
    }
}

/// Up to `max` rows of the current result set, as the app shows them, and whether the set
/// ended.
async fn read(
    qr: &mut QueryResult<'_, 'static, TextProtocol>,
    columns: &[Column],
    max: usize,
) -> Result<(Vec<Vec<Cell>>, bool), mysql_async::Error> {
    let mut rows = Vec::new();
    while rows.len() < max {
        match qr.next().await? {
            Some(row) => rows.push(cells(columns, &row)),
            None => return Ok((rows, true)),
        }
    }
    Ok((rows, false))
}

/// The rest of the current result set, read and dropped: how many rows.
async fn drain(qr: &mut QueryResult<'_, 'static, TextProtocol>) -> Result<u64, mysql_async::Error> {
    let mut n = 0;
    while qr.next().await?.is_some() {
        n += 1;
    }
    Ok(n)
}

/// The result sets after the current one (a procedure's), read and dropped: how many of them had
/// rows.
async fn rest(qr: &mut QueryResult<'_, 'static, TextProtocol>) -> Result<u32, mysql_async::Error> {
    let mut sets = 0;
    while !qr.is_empty() {
        if qr.columns().is_some_and(|c| !c.is_empty()) {
            sets += 1;
        }
        drain(qr).await?;
    }
    Ok(sets)
}

/// The values of `row` as the app shows them.
fn cells(columns: &[Column], row: &Row) -> Vec<Cell> {
    (0..row.len()).map(|i| columns.get(i).and_then(|c| display(c, row.as_ref(i)))).collect()
}

/// What the server said of the statement beyond its outcome, from its last OK packet (read only
/// once its result ended: before, it is the previous statement's).
fn info_of(qr: &QueryResult<'_, 'static, TextProtocol>) -> StatementInfo {
    let message = qr.info();
    StatementInfo {
        insert_id: qr.last_insert_id(),
        warnings: qr.warnings(),
        message: (!message.trim().is_empty()).then(|| message.into_owned()),
        more_results: 0,
        not_undone: Vec::new(),
    }
}

/// Send `info` of statement `index` of run `id`, when it says anything.
fn send_info(env: &Env<'_>, id: u64, index: usize, info: &StatementInfo) {
    if *info != StatementInfo::default() {
        let _ = env.events.send(DbEvent::Info { id, index, info: info.clone() });
    }
}

/// The words of `sql` (keywords and names, upper case), in dialect `d`.
fn words(sql: &str, d: Dialect) -> Vec<String> {
    lex_in(sql, d).into_iter().filter(Token::is_word).map(|t| t.text(sql).to_ascii_uppercase()).collect()
}

/// The first word of `sql` (upper case), in dialect `d`: `None` when it does not start with
/// one (an executable comment, a parenthesis).
fn first_word(sql: &str, d: Dialect) -> Option<String> {
    lex_in(sql, d).into_iter().find(|t| !t.is_trivia()).filter(Token::is_word).map(|t| t.text(sql).to_ascii_uppercase())
}

/// Whether `sql` is an `EXPLAIN` (or `DESCRIBE`/`DESC`, its other names).
fn explains(sql: &str, d: Dialect) -> bool {
    matches!(first_word(sql, d).as_deref(), Some("EXPLAIN" | "DESCRIBE" | "DESC"))
}

/// Whether `sql` starts with `ANALYZE` (MariaDB's `ANALYZE <statement>`, or `ANALYZE TABLE`).
fn analyzes(sql: &str, d: Dialect) -> bool {
    first_word(sql, d).as_deref() == Some("ANALYZE")
}

/// Whether the session's `sql_select_limit` applies to `sql`, from its first word: a query
/// (`SELECT`, `WITH`, `TABLE`, `VALUES`), a listing ([`lists`]), or text that does not start
/// with a word (a parenthesis, an executable comment). Only before such a statement is the limit
/// set: any other statement keeps the diagnostics of the one before (`SHOW WARNINGS` lists the
/// warnings of the last statement that is not a diagnostic one, and a `SET` of the session's
/// would be).
fn limit_applies(sql: &str, d: Dialect) -> bool {
    match first_word(sql, d) {
        None => true,
        Some(w) => matches!(w.as_str(), "SELECT" | "WITH" | "TABLE" | "VALUES") || lists(sql, d),
    }
}

/// Whether `sql` has a `LIMIT` of its own outside parentheses: it wins over `sql_select_limit`,
/// so the session's limit does not stop its result.
fn own_limit(sql: &str, d: Dialect) -> bool {
    let mut depth = 0usize;
    lex_in(sql, d).iter().any(|t| {
        match t.kind {
            Tok::LParen => depth += 1,
            Tok::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0 && t.is_word() && t.text(sql).eq_ignore_ascii_case("LIMIT")
    })
}

/// Whether `sql` is a listing the server cuts at `sql_select_limit` (`SHOW` but its diagnostics,
/// `DESCRIBE`/`DESC` of a table, not of a statement: that is an `EXPLAIN`): it is read without
/// the page limit, to its end.
fn lists(sql: &str, d: Dialect) -> bool {
    let w = words(sql, d);
    match w.first().map(String::as_str) {
        Some("DESCRIBE" | "DESC") => !matches!(
            w.get(1).map(String::as_str),
            Some(
                "ANALYZE"
                    | "FORMAT"
                    | "FOR"
                    | "SELECT"
                    | "WITH"
                    | "TABLE"
                    | "VALUES"
                    | "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "REPLACE"
            )
        ),
        Some("SHOW") => !matches!(w.get(1).map(String::as_str), Some("WARNINGS" | "ERRORS" | "COUNT")),
        _ => false,
    }
}

/// Whether `sql` is a diagnostic statement and nothing else: `SHOW WARNINGS` or `SHOW ERRORS`,
/// with a `LIMIT` of numbers or none, or `SHOW COUNT(*) WARNINGS` or `ERRORS`. It reads what the
/// statement before it left, and runs nothing else.
fn diagnostic(sql: &str, d: Dialect) -> bool {
    let toks: Vec<Token> = lex_in(sql, d).into_iter().filter(|t| !t.is_trivia()).collect();
    let is = |t: &Token, w: &str| t.is_word() && t.text(sql).eq_ignore_ascii_case(w);
    let which = |t: &Token| is(t, "WARNINGS") || is(t, "ERRORS");
    match toks.as_slice() {
        [show, count, l, star, r, w] if is(show, "SHOW") && is(count, "COUNT") => {
            l.kind == Tok::LParen && star.text(sql) == "*" && r.kind == Tok::RParen && which(w)
        }
        [show, w, rest @ ..] if is(show, "SHOW") && which(w) => match rest {
            [] => true,
            [limit, args @ ..] => {
                is(limit, "LIMIT")
                    && !args.is_empty()
                    && args.iter().all(|t| matches!(t.kind, Tok::Number | Tok::Comma) || is(t, "OFFSET"))
            }
        },
        _ => false,
    }
}

/// Whether `sql` reads what the statement before it did (`ROW_COUNT()`, `FOUND_ROWS()`).
/// A call of the function, not a name spelled so (a column `row_count`).
fn reads_outcome(sql: &str, d: Dialect) -> bool {
    let toks: Vec<Token> = lex_in(sql, d).into_iter().filter(|t| !t.is_trivia()).collect();
    toks.windows(2).any(|w| {
        w[0].is_word()
            && matches!(w[0].text(sql).to_ascii_uppercase().as_str(), "ROW_COUNT" | "FOUND_ROWS")
            && w[1].kind == Tok::LParen
    })
}

/// Whether the paging limit (`sql_select_limit` at a page and one row more) only cuts what `sql`
/// shows: a plain read, as the classifier reads it (`risk`). Not one that writes (`SELECT … INTO
/// OUTFILE` or `DUMPFILE`, whose file the limit would cut while the run says it succeeded), sets
/// variables (`SELECT … INTO @v`), runs code the text does not show (a stored or loadable
/// function, which would run for the rows up to the limit only, an `EXECUTE`, an executable
/// comment), or that the classifier cannot read: such a statement runs without the app's limit
/// and its result is read to its end.
fn pages_plainly(r: &Risk, sql: &str, d: Dialect) -> bool {
    r.class == Class::Read
        && !r.writes
        && !r.read_write
        && r.read_only().is_ok()
        && !runs_server_code(sql, d, r.runs_code)
}

/// Whether `sql` reads with a locking clause (`FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE`).
fn locking(sql: &str, d: Dialect) -> bool {
    let w = words(sql, d);
    w.windows(2).any(|p| p[0] == "FOR" && (p[1] == "UPDATE" || p[1] == "SHARE"))
        || w.windows(4).any(|p| p == ["LOCK", "IN", "SHARE", "MODE"])
}

/// Tell the app the level the session's reads run in (the open transaction's, else the next
/// one's), when that changed.
fn report_isolation(env: &Env<'_>, s: &mut State) {
    let isolation = s.tracked.isolation();
    if isolation != s.isolation {
        s.isolation = isolation;
        let _ = env.events.send(DbEvent::Isolation(isolation));
    }
}

/// Whether `sql` ends the transaction and opens another at once: `COMMIT`/`ROLLBACK … AND CHAIN`
/// (not `AND NO CHAIN`).
fn chains(sql: &str, d: Dialect) -> bool {
    let w = words(sql, d);
    matches!(w.first().map(String::as_str), Some("COMMIT" | "ROLLBACK"))
        && w.windows(2).any(|p| p[0] == "AND" && p[1] == "CHAIN")
}

/// The command a statement without rows ran, as its outcome names it (`CREATE TABLE`, `SET`), and
/// whether its count is of rows it changed (`INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `LOAD`).
pub(crate) fn command_tag(sql: &str, d: Dialect) -> (String, bool) {
    let words = words(sql, d);
    let Some(first) = words.first() else { return (String::new(), false) };
    let dml = |w: &str| matches!(w, "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD");
    if dml(first) {
        return (first.clone(), true);
    }
    // `WITH … UPDATE`/`DELETE`.
    if first == "WITH"
        && let Some(w) = words.iter().find(|w| dml(w))
    {
        return (w.clone(), true);
    }
    if matches!(first.as_str(), "CREATE" | "DROP" | "ALTER") {
        // The kind of object, past what may come before it (`OR REPLACE`, `TEMPORARY`, `UNIQUE`,
        // `DEFINER = …`, `ALGORITHM = …`, `SQL SECURITY …`).
        let kinds = [
            "TABLE",
            "VIEW",
            "INDEX",
            "PROCEDURE",
            "FUNCTION",
            "TRIGGER",
            "EVENT",
            "DATABASE",
            "SCHEMA",
            "USER",
            "ROLE",
            "SERVER",
            "TABLESPACE",
            "LOGFILE",
            "INSTANCE",
            "RESOURCE",
            "SPATIAL",
        ];
        if let Some(obj) = words[1..].iter().find(|w| kinds.contains(&w.as_str())) {
            return (format!("{first} {obj}"), false);
        }
    }
    (first.clone(), false)
}

/// The outcome of a statement without rows that changed `affected` rows.
fn outcome_of(sql: &str, d: Dialect, affected: u64) -> Outcome {
    let (tag, dml) = command_tag(sql, d);
    if dml { Outcome::Affected(affected) } else { Outcome::Command(tag) }
}

/// Ask the server what only it can tell for the allowlist about `sql`, right before the app runs
/// it again or counts it: whether a name it reads is a view (whose query may call anything) or a
/// table the server's own. `Ok` with what the session has (its transaction isolation and time
/// limits) when nothing is in the way; the refusal otherwise (a text off the allowlist is
/// refused without asking).
async fn asked_server(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
) -> Result<Result<Asked, DbError>, Closed> {
    let names = match risk::names(sql, s.judge()) {
        Ok(names) => names,
        Err(why) => return Ok(Err(DbError::NotRepeatable(why))),
    };
    let ask = check_sql(&names, s.dialect, &env.names);
    env.busy.store(true, Ordering::SeqCst);
    type Answer = (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);
    let answer = match ask.as_slice() {
        // MariaDB: the session's own values, then the lookup, bounded. A cancel between them
        // leaves the lookup unsent.
        [session, lookup] => {
            type Session = (Option<String>, Option<String>, Option<String>, Option<String>);
            match link.guard(Some(env.killer), conn.query_first::<Session, _>(session.as_str())).await? {
                Ok(Some(_)) if env.asked.asked() => {
                    idle(env, link).await;
                    return Ok(Err(DbError::Cancelled));
                }
                Ok(Some((isolation, statement, lock, sort))) => link
                    .guard(Some(env.killer), conn.query_first::<Option<String>, _>(lookup.as_str()))
                    .await?
                    .map(|view| Some((isolation, view.flatten(), statement, lock, sort))),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }
        ask => link.guard(Some(env.killer), conn.query_first::<Answer, _>(ask.concat())).await?,
    };
    let cancelled = env.asked.asked();
    idle(env, link).await;
    Ok(match answer {
        Ok(Some((_, Some(view), _, _, _))) => Err(DbError::NotRepeatable(NotRepeatable::NotATable(view))),
        Ok(Some((isolation, None, statement, lock, sort))) => Ok(Asked {
            isolation: isolation.unwrap_or_default(),
            statement: statement.as_deref().and_then(|v| env.names.family().session_limit(v)),
            lock: lock.and_then(|v| v.trim().parse().ok()),
            sort_length: sort.and_then(|v| v.trim().parse().ok()),
        }),
        Ok(None) => Err(DbError::NotRepeatable(NotRepeatable::Unreadable)),
        Err(e) => Err(own_failure(&e, cancelled)),
    })
}

/// What the allowlist's question ([`asked_server`]) learnt of the session besides.
pub(crate) struct Asked {
    /// Its transaction isolation, as the server writes it (`REPEATABLE-READ`).
    pub(crate) isolation: String,
    /// The time limit of its `SELECT`s (`max_execution_time`, MariaDB's `max_statement_time`),
    /// when it has one. The question's own `MAX_EXECUTION_TIME` hint limits the question alone
    /// and leaves this variable as the session has it (unlike `SET_VAR`).
    pub(crate) statement: Option<Duration>,
    /// MariaDB: the session's `lock_wait_timeout` in seconds (0 is not to wait at all).
    pub(crate) lock: Option<u64>,
    /// The session's `max_sort_length`: the bytes of a string the server sorts and groups by
    /// (a group count's values at least this long may share a group with others).
    pub(crate) sort_length: Option<u64>,
}

/// `sql`, a `SELECT` of the app's own, stopped by the server after `statement` and given at most
/// `BOUNDED_LOCK_WAIT` (1 s) to wait for a metadata lock, for this statement alone, as the
/// server's family `f` writes it ([`Family::bounded_select`]). The time limit is never longer
/// than the one the session has (`asked`), so a shorter limit the user set stays. `hints` go with
/// MySQL's optimizer hints. With the time limit that applies; `None` for a text that does not
/// start with `SELECT`.
pub(crate) fn bounded_select(
    sql: &str,
    statement: Duration,
    asked: &Asked,
    f: &dyn Family,
    hints: &str,
) -> Option<(String, Duration)> {
    let statement = asked.statement.map_or(statement, |s| s.min(statement));
    f.bounded_select(sql, statement, asked.lock, hints)
}

/// The text a count or a group count of the app's own sends for `sql` to a server of family `f`
/// (the engine its version line names, whatever greets: the allowlist's question that comes
/// first named that engine's time limit, which the other engine lacks), with the time limit it
/// applies. With `limit`, [`bounded_select`]. Without one (`[results] count_timeout = "off"`),
/// the lock wait bound alone ([`Family::lock_bounded_select`]): a lock another session holds
/// ends it with `LockTimeout`, as with a limit, and no time limit is added. `sql` as written for
/// a text that does not start with `SELECT`.
pub(crate) fn count_text<'a>(
    sql: &'a str,
    limit: Option<Duration>,
    asked: &Asked,
    f: &dyn Family,
) -> (std::borrow::Cow<'a, str>, Option<Duration>) {
    let bounded = match limit {
        Some(l) => bounded_select(sql, l, asked, f, "").map(|(text, applied)| (text, Some(applied))),
        None => f.lock_bounded_select(sql, asked.lock).map(|text| (text, None)),
    };
    match bounded {
        Some((text, applied)) => (text.into(), applied),
        None => (sql.into(), None),
    }
}

/// ER_QUERY_TIMEOUT: MySQL stopped a `SELECT` at its `MAX_EXECUTION_TIME`.
const QUERY_TIMEOUT: u16 = 3024;

/// ER_STATEMENT_TIMEOUT: MariaDB stopped a statement at its `max_statement_time`.
const STATEMENT_TIMEOUT: u16 = 1969;

/// A failed statement of a read of the app's own as the UI hears it: as [`failure`] says it, but
/// `KILL QUERY` is a cancel only when the user had asked for one for this run when the answer
/// came (`cancelled`). Someone else's is the server's words.
fn own_failure(e: &mysql_async::Error, cancelled: bool) -> DbError {
    match failure(e) {
        (_, true) if !cancelled => my_error(e),
        (why, _) => why,
    }
}

/// A failed read of the app's own with time limit `applied` ([`bounded_select`]): the server
/// stopping it there is [`DbError::TimedOut`]; anything else as [`own_failure`] says it (a lock
/// wait past its limit `LockTimeout`).
fn bounded_failure(e: &mysql_async::Error, applied: Option<Duration>, cancelled: bool) -> DbError {
    match (e, applied) {
        (mysql_async::Error::Server(s), Some(d)) if s.code == QUERY_TIMEOUT || s.code == STATEMENT_TIMEOUT => {
            DbError::TimedOut(d)
        }
        (e, _) => own_failure(e, cancelled),
    }
}

/// The parts of a name as written (`` shop.`my table` ``, `"a.b"` under `ANSI_QUOTES`), unquoted,
/// lower case; `*` parts left out.
fn name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' | '"' => {
                while let Some(d) = chars.next() {
                    if d == c {
                        if chars.peek() == Some(&c) {
                            chars.next();
                            cur.push(c);
                        } else {
                            break;
                        }
                    } else {
                        cur.push(d);
                    }
                }
            }
            '.' => parts.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    parts.push(cur);
    parts.into_iter().filter(|p| p != "*").map(|p| p.to_lowercase()).collect()
}

/// The question [`asked_server`] asks for `names` (every name a statement writes, as
/// `risk::mysql::names` gives them) on the server the session's names `n` are of (the engine
/// its version line names, whatever greets): the session's transaction isolation (its variable
/// as `n` names it) and the time limit of a `SELECT` as that engine names it, and the first of
/// the names that is a view or a table of the server's own (`information_schema.TABLES` rows
/// other than `BASE TABLE` and MariaDB's `SYSTEM VERSIONED`), compared without case; on MariaDB
/// the session's lock wait too ([`Asked::lock`]). A name may be a table of the current
/// database, a database's table (`db.t`), a column of a table (`t.c`, `db.t.c`) or an alias:
/// every reading that can name a table is asked about. In one statement or more, as the family
/// writes it ([`Family::check_sql`]).
pub(crate) fn check_sql(names: &[String], d: Dialect, n: &SessionNames) -> Vec<String> {
    let cond = name_condition(names, d);
    let lookup = format!(
        "(SELECT CONCAT(t.TABLE_SCHEMA, '.', t.TABLE_NAME) \
         FROM information_schema.TABLES t WHERE t.TABLE_TYPE NOT IN ('BASE TABLE', 'SYSTEM VERSIONED') \
         AND ({cond}) LIMIT 1)"
    );
    n.family().check_sql(n.isolation_var(), &lookup)
}

/// The rows of `information_schema.TABLES t` that `names` may name, without case: a bare name a
/// table of the current database, a qualified one a database's table (or a table's column).
fn name_condition(names: &[String], d: Dialect) -> String {
    let mut bare: Vec<String> = Vec::new();
    let mut qualified: Vec<(String, String)> = Vec::new();
    for name in names {
        let parts = name_parts(name);
        match parts.as_slice() {
            [t] => bare.push(t.clone()),
            [a, b] => {
                qualified.push((a.clone(), b.clone()));
                bare.push(a.clone());
            }
            [a, b, ..] => qualified.push((a.clone(), b.clone())),
            [] => {}
        }
    }
    bare.sort();
    bare.dedup();
    qualified.sort();
    qualified.dedup();
    let lit = |s: &str| d.quote_literal(s);
    let mut cond = Vec::new();
    if !bare.is_empty() {
        let list: Vec<String> = bare.iter().map(|b| lit(b)).collect();
        cond.push(format!(
            "(LOWER(t.TABLE_SCHEMA) = LOWER(DATABASE()) AND LOWER(t.TABLE_NAME) IN ({}))",
            list.join(", ")
        ));
    }
    if !qualified.is_empty() {
        let list: Vec<String> = qualified.iter().map(|(a, b)| format!("({}, {})", lit(a), lit(b))).collect();
        cond.push(format!("(LOWER(t.TABLE_SCHEMA), LOWER(t.TABLE_NAME)) IN ({})", list.join(", ")));
    }
    if cond.is_empty() { "FALSE".to_string() } else { cond.join(" OR ") }
}

/// Whether a statement sets settings of the next transaction only ([`sets_next_transaction`]),
/// in the order of how much it says: `Maybe` over `Yes` over `No`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SetsNext {
    /// It does not.
    #[default]
    No,
    /// It does, once it succeeded: `SET TRANSACTION …`, `SET @@transaction_isolation = …`.
    Yes,
    /// It may, whether it succeeded or not (code of the server's that may have run in part, or
    /// text that is not read): a `CALL`, an `EXECUTE`, an executable comment `/*! … */`.
    Maybe,
}

/// Whether `sql` sets settings of the next transaction only, which the server does not report
/// ([`sets_next_isolation`], [`sets_next_access`]), or whether it may ([`SetsNext::Maybe`]: a
/// `CALL`, an `EXECUTE` of a prepared text, an executable comment `/*! … */`, whose text is not
/// read). A stored function cannot: the statement that calls it is a transaction already. On a
/// session that does not know whether its server reads dollar quotes, the stronger answer of
/// the two readings; on one judged on both engines of the family (`judged`), the stronger
/// answer of the two engines' readings (MariaDB reads a MySQL 8 version comment as a comment).
pub(crate) fn sets_next_transaction(sql: &str, d: Dialect, judged: Judged) -> SetsNext {
    crate::engine::judged_dialects(d, judged)
        .into_iter()
        .flat_map(crate::engine::dollar_readings)
        .map(|d| sets_next_in(sql, d))
        .max()
        .unwrap_or_default()
}

/// [`sets_next_transaction`] in one reading, dialect `d`.
fn sets_next_in(sql: &str, d: Dialect) -> SetsNext {
    if crate::engine::skips_mysql_version_comments(d) && mariadb_skips_all(sql) {
        return SetsNext::No;
    }
    let toks = set_tokens(sql, d);
    if toks.iter().any(|t| t.kind == Tok::ExecComment) {
        return SetsNext::Maybe;
    }
    if matches!(first_word(sql, d).as_deref(), Some("CALL" | "EXECUTE")) {
        return SetsNext::Maybe;
    }
    if sets_next_isolation(sql, d) || sets_next_access(sql, d) { SetsNext::Yes } else { SetsNext::No }
}

/// Whether MariaDB runs none of `sql`: the whole text (blanks around it aside) is one
/// executable comment with a five-digit version from 50700 to 99999 (`/*!80000 … */`, MySQL 5.7
/// and later), which MariaDB reads as a plain comment, ending at the first `*/` whatever lies
/// before it. 99997 is left out: a MariaDB Galera node runs it. Anything else (text before or
/// after the comment, another version) is read as on MySQL.
fn mariadb_skips_all(sql: &str) -> bool {
    let text = sql.trim();
    let Some(rest) = text.strip_prefix("/*!") else { return false };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let skipped = digits == 5 && rest[..5].parse::<u32>().is_ok_and(|v| (50700..=99999).contains(&v) && v != 99997);
    // The comment ends at the first `*/` after its opening, and nothing follows it.
    skipped && rest.find("*/").is_some_and(|at| at + 2 == rest.len())
}

/// Whether `sql` sets the isolation level of the next transaction only, which the server does not
/// report as the session's: `SET TRANSACTION ISOLATION LEVEL …` (no `SESSION` nor `GLOBAL` before
/// `TRANSACTION`), or an assignment to the variable by its `@@` name without a scope
/// (`SET @@transaction_isolation = …`, `@@tx_isolation`, `` @@`transaction_isolation` ``).
/// Reading it (`SET @a = @@transaction_isolation`) sets nothing.
pub(crate) fn sets_next_isolation(sql: &str, d: Dialect) -> bool {
    sets_next(sql, d, &[&["ISOLATION"]], &["@@transaction_isolation", "@@tx_isolation"])
}

/// Whether `sql` sets the access mode of the next transaction only: `SET TRANSACTION READ ONLY`
/// or `READ WRITE` (no `SESSION` nor `GLOBAL`), or an assignment to `@@transaction_read_only`
/// (`@@tx_read_only`) without a scope.
pub(crate) fn sets_next_access(sql: &str, d: Dialect) -> bool {
    // `READ COMMITTED` and `READ UNCOMMITTED` are isolation levels.
    sets_next(sql, d, &[&["READ", "ONLY"], &["READ", "WRITE"]], &["@@transaction_read_only", "@@tx_read_only"])
}

/// The tokens of `sql`, without trivia.
fn set_tokens(sql: &str, d: Dialect) -> Vec<Token> {
    lex_in(sql, d).into_iter().filter(|t| !t.is_trivia()).collect()
}

/// Whether `sql` is `SET TRANSACTION …` naming a characteristic by one of the word sequences
/// `words` (`ISOLATION`; `READ ONLY`, `READ WRITE`), or a `SET` whose assignments' targets
/// include one of `names` (lower case, `@@` without a scope).
fn sets_next(sql: &str, d: Dialect, words: &[&[&str]], names: &[&str]) -> bool {
    let toks = set_tokens(sql, d);
    let upper = |i: usize| toks.get(i).filter(|t| t.is_word()).map(|t| t.text(sql).to_ascii_uppercase());
    if upper(0).as_deref() != Some("SET") {
        return false;
    }
    if upper(1).as_deref() == Some("TRANSACTION") {
        // The words after `TRANSACTION`, in order (commas between characteristics left out).
        let said: Vec<String> = (2..toks.len()).filter_map(upper).collect();
        return words.iter().any(|w| said.windows(w.len()).any(|s| s.iter().map(String::as_str).eq(w.iter().copied())));
    }
    // The assignments' targets: right after `SET` or after a comma outside parentheses, up to
    // the `=` (`:=`) that follows. A variable's name as written runs from its first `@` to what
    // ends it: `` @@`name` `` lexes as an `@` and a variable, `@@session.name` as one variable.
    let at = |t: &Token| t.kind == Tok::Variable || (t.kind == Tok::Op && t.text(sql) == "@");
    let mut depth = 0i32;
    let mut targets = vec![1];
    for (i, tok) in toks.iter().enumerate().skip(1) {
        match tok.kind {
            Tok::LParen => depth += 1,
            Tok::RParen => depth -= 1,
            Tok::Comma if depth == 0 => targets.push(i + 1),
            _ => {}
        }
    }
    targets.into_iter().any(|i| {
        if !toks.get(i).is_some_and(at) {
            return false;
        }
        let mut name = String::new();
        let mut end = toks[i].start;
        let mut next = toks.len();
        for (j, n) in toks.iter().enumerate().skip(i) {
            let part = at(n) || matches!(n.kind, Tok::Dot | Tok::Ident | Tok::Keyword | Tok::QuotedIdent);
            if n.start != end || !part {
                next = j;
                break;
            }
            name.push_str(n.text(sql));
            end = n.end;
        }
        // `:=` may lex as `:` and `=`.
        let assigned = toks.get(next).is_some_and(|n| n.kind == Tok::Op && matches!(n.text(sql), "=" | ":=" | ":"));
        // Quoted parts unquoted: backticks, and double quotes under `ANSI_QUOTES` (which MySQL 8
        // refuses after `@@`, but reading them costs nothing and errs on the safe side).
        let name = name.to_ascii_lowercase().replace(['`', '"'], "");
        assigned && names.contains(&name.as_str())
    })
}

/// Whether `sql` starts or ends a transaction by its first word (`START TRANSACTION`, `BEGIN`,
/// `COMMIT`, `ROLLBACK`): with none open, a `COMMIT` or `ROLLBACK` still clears the settings the
/// next transaction had of its own.
fn begins_or_ends(sql: &str, d: Dialect) -> bool {
    matches!(first_word(sql, d).as_deref(), Some("START" | "BEGIN" | "COMMIT" | "ROLLBACK"))
}

/// A read of the app's own outside a transaction (`open`: one was open before it) while the next
/// transaction has settings of its own, or may have ([`Tracked::next_once`]): it would start a
/// transaction (or read in one the server starts for it) and use them up, so it is refused.
fn keeps_next(s: &State, open: bool) -> Result<(), DbError> {
    if !open && s.tracked.next_once { Err(DbError::NextTransactionSet) } else { Ok(()) }
}

/// Refused ([`DbError::LockingRead`]) when a read of the app's own would lock the rows it reads:
/// it runs in the user's transaction (one open before it, `was_open`, or open now) whose level
/// is `SERIALIZABLE` or not known (InnoDB reads every row of such a transaction with a shared
/// lock). With autocommit off and none open it runs in a transaction of its own at `REPEATABLE
/// READ` ([`read_own_as`]), which reads without locks.
fn no_locking_read(s: &State, was_open: bool) -> Result<(), DbError> {
    let in_tx = was_open || s.tx.open;
    let plain = matches!(
        s.tracked.isolation(),
        Some(Isolation::ReadUncommitted | Isolation::ReadCommitted | Isolation::RepeatableRead)
    );
    if in_tx && !plain { Err(DbError::LockingRead) } else { Ok(()) }
}

/// Whether a read of the app's own in the user's transaction reads its snapshot: one is open
/// and the server says its level is `REPEATABLE READ` (InnoDB's consistent read for the whole
/// transaction). `READ COMMITTED` reads the latest committed rows at each statement, and
/// `SERIALIZABLE` is refused before ([`no_locking_read`]).
fn in_snapshot(s: &State, asked: &Asked) -> bool {
    s.tx.open && asked.isolation == "REPEATABLE-READ"
}

/// Whether a transaction is open on the session before a read of the app's own: the user's
/// tracked transaction, or one the server says is open (the status flags of its last answer, or
/// of a `COM_PING` when there is none). Open when the server cannot say: the read then keeps to
/// that transaction and never sets, starts or ends one, so it never commits or rolls back what
/// the user did.
async fn open_before(conn: &mut Conn, link: &mut Link, s: &State) -> Result<bool, Closed> {
    if s.tx.open {
        return Ok(true);
    }
    if let Some(p) = conn.last_ok_packet() {
        return Ok(p.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS));
    }
    Ok(match link.guard(None, conn.ping()).await? {
        Ok(()) => conn.last_ok_packet().is_none_or(|p| p.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS)),
        Err(_) => true,
    })
}

/// Open a read of the app's own in a transaction of its own: read-only, at `REPEATABLE READ` for
/// this one transaction. At `SERIALIZABLE` InnoDB reads every row of a transaction with a shared
/// lock, which would make the read wait for other sessions' writes and hold them up; at
/// `REPEATABLE READ` it reads one consistent snapshot without locks. `SET TRANSACTION` (without
/// `SESSION`) sets the next transaction only, so the session's own level is left as it was.
///
/// Only when no transaction was open before the app's own reads ([`open_before`]). Without
/// autocommit (`autocommit` false) one of them (the allowlist's question) may have opened a
/// transaction since, in which the level cannot be set: that one holds the app's own reads only
/// and is ended first (`START TRANSACTION` would end it all the same). When `START TRANSACTION` fails, the
/// level set for it is cleared again (`ROLLBACK` with no transaction), so it never applies to the
/// user's next transaction. A failure comes with whether the user had asked for a cancel for this
/// run when it was answered: what is done after it changes nothing.
async fn begin_own(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    autocommit: bool,
) -> Result<Result<(), (mysql_async::Error, bool)>, Closed> {
    if !autocommit && let Err(e) = link.guard(None, conn.query_drop(COMMIT)).await? {
        return Ok(Err((e, env.asked.asked())));
    }
    if let Err(e) = link.guard(None, conn.query_drop("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")).await? {
        return Ok(Err((e, env.asked.asked())));
    }
    let Err(e) = link.guard(None, conn.query_drop("START TRANSACTION READ ONLY")).await? else {
        return Ok(Ok(()));
    };
    let cancelled = env.asked.asked();
    if !link.tainted() {
        let _ = link.guard(None, conn.query_drop(ROLLBACK)).await?;
    }
    Ok(Err((e, cancelled)))
}

/// Count with `sql` (the app's `SELECT COUNT(*) FROM (…) AS datarig_count` of a statement on the
/// allowlist, checked again here): one statement, after the allowlist's question. Inside the
/// user's transaction at `REPEATABLE READ` it counts in the transaction's snapshot (InnoDB's
/// consistent read), which the answer says ([`in_snapshot`]); at `SERIALIZABLE` or a level not
/// known it would lock every row it reads until the user ends the transaction, so it is refused
/// unsent ([`no_locking_read`]). Outside it, with autocommit the
/// statement is a consistent read of its own; without autocommit it would open a transaction
/// (locking every row it reads at `SERIALIZABLE`) and leave it open, so when no transaction was
/// open before ([`open_before`]) it counts in a read-only one of its own ([`begin_own`]) that it
/// ends. With `limit` the server stops it then ([`bounded_select`], for the statement alone,
/// also inside the user's transaction): [`DbError::TimedOut`]. With or without it, it gives up
/// behind a lock another session holds ([`count_text`]).
async fn count(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
    limit: Option<Duration>,
) -> Result<(Result<u64, DbError>, bool), Stop> {
    if let Err(why) = risk::repeatable(sql, s.judge()) {
        return Ok((Err(DbError::NotRepeatable(why)), false));
    }
    let was_open = open_before(conn, link, s).await?;
    if let Err(why) = keeps_next(s, was_open) {
        return Ok((Err(why), false));
    }
    if let Err(why) = no_locking_read(s, was_open) {
        return Ok((Err(why), false));
    }
    let asked = match asked_server(conn, link, env, s, sql).await? {
        Ok(asked) => asked,
        Err(why) => return Ok((Err(why), false)),
    };
    let snapshot = in_snapshot(s, &asked);
    let (text, applied) = count_text(sql, limit, &asked, env.names.family());
    let result = read_own(conn, link, env, s, &text, was_open, applied).await?;
    let result = result.and_then(|counted| match counted {
        Some(n) => n.trim().parse::<u64>().map_err(|_| DbError::NoResult),
        None => Err(DbError::NoResult),
    });
    Ok((result, snapshot))
}

/// Read up to `max_rows` rows of `sql` (the app's plain read beside a result, on the allowlist,
/// checked again here) and whether another followed, read as a count is ([`count`]): after the
/// allowlist's question, inside the user's transaction (its snapshot at `REPEATABLE READ`),
/// refused where a count is ([`no_locking_read`], [`keeps_next`]), waiting a short while at most
/// behind a lock another session holds ([`count_text`]). The server stops the result one row
/// past the peek (`sql_select_limit`, the session's, set as paging sets it): that row only says
/// that more follow.
async fn peek(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
    max_rows: usize,
) -> Result<Result<PeekedRows, DbError>, Stop> {
    if let Err(why) = risk::repeatable(sql, s.judge()) {
        return Ok(Err(DbError::NotRepeatable(why)));
    }
    let was_open = open_before(conn, link, s).await?;
    if let Err(why) = keeps_next(s, was_open) {
        return Ok(Err(why));
    }
    if let Err(why) = no_locking_read(s, was_open) {
        return Ok(Err(why));
    }
    let asked = match asked_server(conn, link, env, s, sql).await? {
        Ok(asked) => asked,
        Err(why) => return Ok(Err(why)),
    };
    let (text, applied) = count_text(sql, None, &asked, env.names.family());
    let wanted = u64::try_from(max_rows).ok().and_then(|n| n.checked_add(1));
    if wanted != s.limit.current {
        let set = format!("SET SESSION sql_select_limit = {}", wanted.map_or("DEFAULT".to_string(), |n| n.to_string()));
        if let Err(e) = link.guard(None, conn.query_drop(set)).await? {
            return Ok(Err(my_error(&e)));
        }
        s.tracked.update(conn);
        s.tracked.select_limit = None;
        s.limit.current = wanted;
    }
    let read = read_own_as(conn, link, env, s, &text, was_open, applied, OwnWant::Peek(max_rows)).await?;
    Ok(read.and_then(|got| match got {
        OwnGot::Peek(rows) => Ok(rows),
        OwnGot::First(_) | OwnGot::Rows(_) => Err(DbError::NoResult),
    }))
}

/// Every row of `text`'s result, each value as the session shows a cell of it: at most `max`
/// kept, and whether more came.
async fn peek_rows(conn: &mut Conn, text: &str, max: usize) -> Result<PeekedRows, mysql_async::Error> {
    let mut qr = conn.query_iter(text).await?;
    let columns = qr.columns().unwrap_or_else(|| Arc::from(Vec::new()));
    let (mut rows, mut more) = (Vec::new(), false);
    while let Some(row) = qr.next().await? {
        match rows.len() < max {
            true => rows.push(cells(&columns, &row)),
            false => more = true,
        }
    }
    Ok(PeekedRows { columns: columns.iter().map(column_meta).collect(), rows, more })
}

/// The one value `text` (a read of the app's own, checked) answers, read as a count is
/// ([`count`]): the session's row limit set aside when it is 0, in a read-only transaction of
/// its own when there was none open before (`was_open`) and the session runs without
/// autocommit, and what the read left in the session said after it. A failure with a time limit
/// `applied` is worded by [`bounded_failure`]. A run cancelled by the time it is ready to read is
/// answered so, without the read.
async fn read_own(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    text: &str,
    was_open: bool,
    applied: Option<Duration>,
) -> Result<Result<Option<String>, DbError>, Stop> {
    let read = read_own_as(conn, link, env, s, text, was_open, applied, OwnWant::First).await?;
    Ok(read.map(|got| match got {
        OwnGot::First(value) => value,
        OwnGot::Rows(..) | OwnGot::Peek(_) => None,
    }))
}

/// What a read of the app's own reads ([`read_own_as`]).
#[derive(Clone, Copy)]
enum OwnWant {
    /// The first row's first value, as text.
    First,
    /// Every row, each value as the session shows a cell of it ([`display`]).
    Rows,
    /// At most this many rows, each value as a result's cell, and whether more came.
    Peek(usize),
}

/// What a read of the app's own read ([`OwnWant`]).
enum OwnGot {
    First(Option<String>),
    /// The rows, and whether the server groups their first column by a prefix
    /// ([`group::rows_within`]).
    Rows(group::GroupRows),
    Peek(PeekedRows),
}

/// [`read_own`], reading what `want` says.
#[allow(clippy::too_many_arguments)]
async fn read_own_as(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    text: &str,
    was_open: bool,
    applied: Option<Duration>,
    want: OwnWant,
) -> Result<Result<OwnGot, DbError>, Stop> {
    // The read's one row comes whatever the user's limit is (unless it is 0).
    if s.limit.current == Some(0) {
        if let Err(e) = link.guard(None, conn.query_drop("SET SESSION sql_select_limit = DEFAULT")).await? {
            return Ok(Err(my_error(&e)));
        }
        s.tracked.update(conn);
        s.tracked.select_limit = None;
        s.limit.current = None;
    }
    let own = !was_open && !s.tx.autocommit;
    if own && let Err((e, cancelled)) = begin_own(conn, link, env, false).await? {
        if e.is_fatal() {
            return Err(Stop::Lost(my_error(&e)));
        }
        return Ok(Err(own_failure(&e, cancelled)));
    }
    env.busy.store(true, Ordering::SeqCst);
    // Cancelled while it was admitted or set up, when nothing ran for the kill to stop: the read
    // is not sent. Looked at with the session busy, so a cancel after this sends its kill.
    let unsent = env.asked.asked();
    s.unheld = env.read_only && !unsent;
    let read = match (unsent, want) {
        (true, _) => Ok(OwnGot::First(None)),
        (false, OwnWant::First) => {
            link.guard(Some(env.killer), conn.query_first::<String, _>(text)).await?.map(OwnGot::First)
        }
        (false, OwnWant::Peek(max)) => {
            link.guard(Some(env.killer), peek_rows(conn, text, max)).await?.map(OwnGot::Peek)
        }
        (false, OwnWant::Rows) => match link.guard(Some(env.killer), group::rows_within(conn, text)).await? {
            Ok(Ok(rows)) => Ok(OwnGot::Rows(rows)),
            // Refused part way through its answer: the rest is not read (nothing more of it is
            // received or kept), the connection is cut, and the session is lost for why.
            Ok(Err(why)) => {
                idle(env, link).await;
                link.taint(why.clone());
                link.cut();
                return Err(Stop::Lost(why));
            }
            Err(e) => Err(e),
        },
    };
    // Whether the user had asked when the answer came: what is done after it changes nothing.
    let cancelled = env.asked.asked();
    idle(env, link).await;
    let fatal = read.as_ref().is_err_and(|e| e.is_fatal());
    // The session holds its mode before its own transaction ends (else in [`after`]).
    if !fatal && let Some(error) = hold_mode(conn, link, env, s).await? {
        return Err(Stop::Lost(error));
    }
    if own && !link.tainted() && !fatal {
        // Nothing to keep: a read.
        let _ = link.guard(None, conn.query_drop(ROLLBACK)).await?;
    }
    let ask = s.tx.open || !s.tx.autocommit;
    if unsent {
        if let Some(error) = after(conn, link, env, s, "", false, ask, false).await? {
            return Err(Stop::Lost(error));
        }
        return Ok(Err(DbError::Cancelled));
    }
    Ok(match read {
        Err(e) if e.is_fatal() => return Err(Stop::Lost(my_error(&e))),
        Err(e) => {
            if let Some(error) = after(conn, link, env, s, "", false, ask, false).await? {
                return Err(Stop::Lost(error));
            }
            Err(bounded_failure(&e, applied, cancelled))
        }
        // Read: what it left in the session too (without autocommit it opened a transaction,
        // which runs in the level the next one was to run in).
        Ok(value) => {
            if let Some(error) = after(conn, link, env, s, "", false, ask, true).await? {
                return Err(Stop::Lost(error));
            }
            Ok(value)
        }
    })
}

/// For this statement alone, no row limit of the session's: the one paging leaves there
/// (`sql_select_limit`, a page and one row more) caps what the planner expects too. A `LIMIT` the
/// statement writes still counts.
pub(crate) const ALL_ROWS: &str = " SET_VAR(sql_select_limit=18446744073709551615)";

/// The planner's estimate of the rows of `sql` (the app's read of a table, on the allowlist,
/// checked again here): after the allowlist's question, its plan in the server's format (never
/// `ANALYZE`), read as a count is ([`read_own`]), stopped after [`ESTIMATE_LIMIT`] and waiting at
/// most `BOUNDED_LOCK_WAIT` (1 s) for a metadata lock, as MySQL bounds it
/// ([`bounded_select`]), MariaDB's JSON under its `SET STATEMENT` bounds. Only while no
/// transaction is open on the session ([`open_before`]): the metadata locks planning takes would
/// last until the user's ends. Not on a server without a plan format (MySQL before 8.0.16):
/// nothing is sent.
async fn estimate(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
) -> Result<Result<u64, DbError>, Stop> {
    let Some(format) = crate::engine::derive(env.facts, &s.tracked).explain else {
        return Ok(Err(DbError::NotSupported));
    };
    if let Err(why) = risk::repeatable(sql, s.judge()) {
        return Ok(Err(DbError::NotRepeatable(why)));
    }
    if open_before(conn, link, s).await? {
        return Ok(Err(DbError::NotSupported));
    }
    if let Err(why) = keeps_next(s, false) {
        return Ok(Err(why));
    }
    let asked = match asked_server(conn, link, env, s, sql).await? {
        Ok(asked) => asked,
        Err(why) => return Ok(Err(why)),
    };
    // A plan that leaves out what a `LIMIT` keeps (MariaDB's JSON) estimates no such statement:
    // its rows would be the table read's, more than the statement returns.
    if !format.shows_limit() && datarig_core::sql::plan::limits_rows(sql, s.dialect) {
        return Ok(Err(DbError::NoResult));
    }
    // The family of the server's greeting bounds it (MySQL's hints inside the `SELECT`,
    // MariaDB's `SET STATEMENT` around the `EXPLAIN`); the time limit is never longer than the
    // session's own (`bounded_select`).
    let family = crate::engine::Greeting::of(env.facts).family();
    let limit = asked.statement.map_or(ESTIMATE_LIMIT, |s| s.min(ESTIMATE_LIMIT));
    let Some((text, applied)) = family.bounded_explain(format, sql, limit, asked.lock, ALL_ROWS) else {
        return Ok(Err(DbError::NotSupported));
    };
    let plan = read_own(conn, link, env, s, &text, false, Some(applied)).await?;
    Ok(plan.and_then(|p| p.and_then(|p| format.estimated_rows(&p)).ok_or(DbError::NoResult)))
}

/// The allowlist's question about `sql` alone (`DbCommand::CheckRepeat`).
async fn check_repeat(
    conn: &mut Conn,
    link: &mut Link,
    env: &Env<'_>,
    s: &mut State,
    sql: &str,
) -> Result<Result<(), DbError>, Stop> {
    let open = open_before(conn, link, s).await?;
    if let Err(why) = keeps_next(s, open) {
        return Ok(Err(why));
    }
    let answer = asked_server(conn, link, env, s, sql).await?.map(|_| ());
    // The catalog read may have opened a transaction (without autocommit): said as any other.
    if answer.is_ok() {
        let ask = s.tx.open || !s.tx.autocommit;
        if let Some(error) = after(conn, link, env, s, "", false, ask, true).await? {
            return Err(Stop::Lost(error));
        }
    }
    Ok(answer)
}

mod apply;
pub(crate) mod export;
mod group;

#[cfg(test)]
mod tests;

/// Whether `sql` may run code of the server's that changes the session without the server saying
/// so (see [`State::routine`]): `runs_code` (a `CALL`, a stored function), an `EXECUTE` (the
/// prepared text is not read), or an executable comment (`/*! CALL p() */`, whose text the
/// classifier reads as a comment); on a session whose client character set the app does not
/// read, any statement.
fn runs_server_code(sql: &str, d: Dialect, runs_code: bool) -> bool {
    // On a session whose client character set the app does not read, any statement may: its text
    // is not read.
    runs_code
        || d.foreign_charset()
        || words(sql, d).first().is_some_and(|w| w == "EXECUTE")
        || lex_in(sql, d).iter().any(|t| t.kind == Tok::ExecComment)
}

/// A statement that may have run code of the server's was stopped before the session could ask
/// what the code changed: its values are not known from now on (said to the app).
fn forget_after_code(env: &Env<'_>, s: &mut State) {
    if std::mem::take(&mut s.routine) {
        s.tracked.forget_values();
        s.values = s.tracked.values();
        if let Some(v) = s.values.clone() {
            let _ = env.events.send(DbEvent::SessionValues(v));
        }
        s.tracked.isolation_after_code(s.tx.open);
        report_isolation(env, s);
    }
}
