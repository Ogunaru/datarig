//! `Execute`: the statements of a run, one after another, each sent as one batch (T-SQL needs no
//! `;` between statements, so one of them may hold several: a `DECLARE` and the statements that
//! use its variable).
//!
//! * The batch's first result set is its result; each result set after it (up to [`MAX_SETS`])
//!   is a result of its own (`SetRows`), sent page by page before the statement's end (its
//!   `Finished`, or the last page of its first result set). Those past the cap are read, dropped
//!   and said ([`StatementInfo::more_results`]), with the server's messages (`PRINT`).
//! * A failure (or a stop) keeps every row the server sent before it: the page being read is
//!   sent first (as its set's rows); the last statement's first result set, kept until then,
//!   comes as its set 0, and a held one's last page as set 0 without columns.
//! * A batch without a result set answers how many rows it changed (the counts the server
//!   reported, summed), else its first word.
//! * A statement before the last runs to its end: its rows come page by page (`StepRows`), then
//!   its outcome (`Finished`). The last one answers the run: its first page (`Page`) or its
//!   outcome (`Done`).
//! * A plain read's result with more rows than a page, its batch one statement (a batch of
//!   several may have more result sets), paged without holding
//!   (`PagingMode::NoHold`) while no transaction is open and the session is known not to open
//!   one for the statement (`IMPLICIT_TRANSACTIONS` off): its request ends right after the first
//!   page and the row that says more follow (`Released` comes before the page; the rest of the
//!   response is stopped, as at the cap), so no request, and no lock its statement took, is left
//!   while the user reads. The next pages come from running it again (`Resume`), its rows before
//!   them read and dropped.
//! * Any other result with more rows than a page is held: its response stays where it stopped, and
//!   `FetchMore` reads on from there, until the result is read to its end, `ClosePortal` closes
//!   it, or another command comes (which ends it first, as the cap does; a peek is refused
//!   instead, with `ResultHeld`, and the result goes on). A held response keeps its request open on the server, with the
//!   locks its statement took, so the app reads such a result to its end at once
//!   (`reads_held_to_end`).
//! * `max_rows`: no row past it is shown; the result ends there. The rest of the response is
//!   stopped (as when a held result ends early, later result sets with it) when the statement
//!   is a plain read as the classifier judges it; any other is read and dropped, so that it runs
//!   to its end: a write that returns rows (`OUTPUT`) is never cut short. A cancel stops it.
//! * A run with a `USE` is refused whole before anything is sent ([`DbError::UseRefused`]):
//!   the session stays in the database it opened in, which the app's view of it follows.
//! * The plan action's text (`SET SHOWPLAN_XML ON`, the statement, `OFF`, cut by `GO` lines) is
//!   sent as the driver's own three batches ([`plan`]).
//! * The last statement, when it reads one table, is described first, so that its result's
//!   columns name the table column each comes from ([`origins`]): a result that may be edited.
//! * The session's `TEXTSIZE` follows the statements it runs ([`Served::textsize_before`],
//!   [`Served::textsize_after`]); while it limits how much of a `(max)`, `text`, `ntext` or
//!   `image` value the server sends, or may, such a result column is marked
//!   ([`values::cut_type`]).

use crate::origins;
use crate::session::{Io, Next, Served, TextSize, Watched};
use crate::values;
use datarig_core::driver::{Cell, ColumnMeta, DbCommand, DbError, DbEvent, Outcome, PagingMode, StatementInfo};
use datarig_core::sql::lexer::{Tok, lex_in};
use datarig_core::sql::risk::{Class, Classifier};
use futures::TryStreamExt;
use std::time::{Duration, Instant};
use tiberius::{QueryItem, QueryStream};

/// What the next item of a response is.
pub(crate) enum Item {
    Row(Vec<Cell>),
    /// The columns of the next result set.
    Set(Vec<ColumnMeta>),
    End,
}

/// What a step of reading came to.
pub(crate) enum Read<T> {
    Got(T),
    /// The run was stopped: the response is to be stopped too.
    Stopped,
    Failed(tiberius::error::Error),
}

/// The next item of `stream`, unless the run is stopped first.
pub(crate) async fn item(io: &Io, stream: &mut QueryStream<'_>) -> Read<Item> {
    let next = async {
        Ok::<_, tiberius::error::Error>(match stream.try_next().await? {
            Some(QueryItem::Row(row)) => Item::Row(values::cells(row)),
            Some(QueryItem::Metadata(meta)) => {
                Item::Set(values::columns(meta.columns(), io.textsize != TextSize::Whole))
            }
            None => Item::End,
        })
    };
    match io.watched(next).await {
        Watched::Done(Ok(item)) => Read::Got(item),
        Watched::Done(Err(e)) => Read::Failed(e),
        Watched::Stopped => Read::Stopped,
    }
}

/// The most result sets of a batch that are shown: its first and those after it, each a result of
/// its own. The sets past them are read and dropped, and counted
/// ([`StatementInfo::more_results`]).
pub(crate) const MAX_SETS: u32 = 100;

/// A page of the current result set.
struct Page {
    rows: Vec<Vec<Cell>>,
    /// The row read past the page, when the result set has more and may show them.
    ahead: Option<Vec<Cell>>,
    /// The result set ended at the next one: that one's columns.
    next: Option<Vec<ColumnMeta>>,
    /// The page ends at the result's cap, the response not read past it.
    capped: bool,
    /// The response failed or was stopped after the page's rows: they are what came before.
    broke: Option<Read<std::convert::Infallible>>,
}

impl Page {
    fn new(rows: Vec<Vec<Cell>>) -> Self {
        Page { rows, ahead: None, next: None, capped: false, broke: None }
    }
}

/// The next page of the current result set: `ahead` first, then up to a page of rows in all, at
/// most `left` (`None`: no limit). The item after them is read only when the result may show it.
/// A failure or a stop keeps the rows read before it ([`Page::broke`]).
async fn read_page(io: &Io, stream: &mut QueryStream<'_>, ahead: Option<Vec<Cell>>, left: Option<u64>) -> Page {
    let take = left.map_or(io.page, |l| io.page.min(usize::try_from(l).unwrap_or(usize::MAX)));
    let mut rows: Vec<Vec<Cell>> = ahead.into_iter().take(take).collect();
    loop {
        if rows.len() >= take && left.is_some_and(|l| l <= rows.len() as u64) {
            return Page { capped: true, ..Page::new(rows) };
        }
        match item(io, stream).await {
            Read::Got(Item::Row(row)) if rows.len() < take => rows.push(row),
            Read::Got(Item::Row(row)) => return Page { ahead: Some(row), ..Page::new(rows) },
            Read::Got(Item::Set(c)) => return Page { next: Some(c), ..Page::new(rows) },
            Read::Got(Item::End) => return Page::new(rows),
            Read::Stopped => return Page { broke: Some(Read::Stopped), ..Page::new(rows) },
            Read::Failed(e) => return Page { broke: Some(Read::Failed(e)), ..Page::new(rows) },
        }
    }
}

/// The rest of a response: the rows left of its current result set, read and dropped (unless
/// `next`: the columns of the next one were read already), then the result sets after it. Each of
/// those, up to [`MAX_SETS`] in all, is sent page by page as result set `set` (from 1) of
/// statement `to` (run, index); the rest, all of them without `to`, are read and dropped. How
/// many were dropped. Should it fail or be stopped, what was read of the set it was in is sent
/// first.
async fn rest(
    io: &Io,
    stream: &mut QueryStream<'_>,
    to: Option<(u64, usize)>,
    mut next: Option<Vec<ColumnMeta>>,
) -> Read<u32> {
    if next.is_none() {
        next = match drop_set(io, stream).await {
            Read::Got(next) => next,
            Read::Stopped => return Read::Stopped,
            Read::Failed(e) => return Read::Failed(e),
        };
    }
    let (mut set, mut dropped) = (0, 0);
    while let Some(columns) = next.take() {
        set += 1;
        let Some((id, index)) = to.filter(|_| set < MAX_SETS) else {
            dropped += 1;
            next = match drop_set(io, stream).await {
                Read::Got(next) => next,
                Read::Stopped => return Read::Stopped,
                Read::Failed(e) => return Read::Failed(e),
            };
            continue;
        };
        let (mut columns, mut ahead) = (Some(columns), None);
        loop {
            let page = read_page(io, stream, ahead, None).await;
            let more = page.ahead.is_some();
            io.send(DbEvent::SetRows { id, index, set, columns: columns.take(), rows: page.rows, more });
            match page.broke {
                Some(Read::Stopped) => return Read::Stopped,
                Some(Read::Failed(e)) => return Read::Failed(e),
                Some(Read::Got(never)) => match never {},
                None => {}
            }
            if !more {
                next = page.next;
                break;
            }
            ahead = page.ahead;
        }
    }
    Read::Got(dropped)
}

/// The rows left of the current result set, read and dropped: the columns of the next one, if
/// one follows.
async fn drop_set(io: &Io, stream: &mut QueryStream<'_>) -> Read<Option<Vec<ColumnMeta>>> {
    loop {
        match item(io, stream).await {
            Read::Got(Item::Row(_)) => {}
            Read::Got(Item::Set(columns)) => return Read::Got(Some(columns)),
            Read::Got(Item::End) => return Read::Got(None),
            Read::Stopped => return Read::Stopped,
            Read::Failed(e) => return Read::Failed(e),
        }
    }
}

/// What the server said beside a statement's result: its messages and the result sets dropped.
fn info(messages: Vec<String>, more_results: u32) -> Option<StatementInfo> {
    let message = (!messages.is_empty()).then(|| messages.join("\n"));
    (message.is_some() || more_results > 0).then_some(StatementInfo {
        insert_id: None,
        warnings: 0,
        message,
        more_results,
        not_undone: Vec::new(),
    })
}

/// How a statement of a run ended.
enum Ran {
    /// It was answered as it should; the run goes on with the next statement.
    Went,
    /// The run ends here (its answer sent, or a result held and ended), then this.
    Stop(Next),
}

/// A failure while statement `sql`'s response is read (the stream dropped): the run's answer,
/// and what comes after.
async fn broke(s: &mut Served, id: u64, sql: &str, read: Read<std::convert::Infallible>) -> Ran {
    // Failed: a transaction the run opened is not said open, whatever is learnt before the answer.
    if let Some(m) = &s.io.manual {
        m.failed.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let answered = match read {
        Read::Stopped => match s.stop(id, &DbError::Cancelled).await {
            Some(()) => {
                s.io.send(DbEvent::Failed { id, error: DbError::Cancelled, cancelled: true });
                Some(())
            }
            None => None,
        },
        Read::Failed(e) => s.failed(id, &e, sql).await,
        Read::Got(never) => match never {},
    };
    Ran::Stop(if answered.is_some() { Next::Wait } else { Next::End })
}

/// Splits a read into what it got, or the failure as a read of nothing.
fn split<T>(read: Read<T>) -> Result<T, Read<std::convert::Infallible>> {
    match read {
        Read::Got(v) => Ok(v),
        Read::Stopped => Err(Read::Stopped),
        Read::Failed(e) => Err(Read::Failed(e)),
    }
}

pub(crate) async fn execute(
    s: &mut Served,
    id: u64,
    statements: &[String],
    paging: PagingMode,
    max_rows: Option<u64>,
    opens: Option<&[bool]>,
) -> Next {
    let Some(last) = statements.len().checked_sub(1) else {
        s.io.send(DbEvent::Done { id, outcome: Outcome::Command(String::new()), elapsed: Duration::ZERO });
        return Next::Wait;
    };
    // A `USE` would move the session without the app following it (its catalogue, keys, table
    // tabs and row edits mean the database it opened in): the run is refused before any of it
    // is sent. The plan action's text refuses one itself ([`plan`]).
    let moves = |sql: &String| {
        datarig_core::sql::plan::mssql::request(sql).is_none() && datarig_core::sql::risk::mssql::moves_database(sql)
    };
    if statements.iter().any(moves) {
        s.io.send(DbEvent::Failed { id, error: DbError::UseRefused, cancelled: false });
        return Next::Wait;
    }
    // A read-only profile's session runs only what the classifier judges a read (the app refuses
    // the rest first): the login's permissions were proved when the session opened, not since.
    if s.read_only && statements.iter().any(|sql| datarig_core::sql::risk::mssql::classify(sql).read_only().is_err()) {
        s.io.send(DbEvent::Failed { id, error: DbError::ReadWriteRefused, cancelled: false });
        return Next::Wait;
    }
    for (index, sql) in statements.iter().enumerate() {
        if last > 0 {
            if index > 0 && s.io.stopping() {
                s.io.send(DbEvent::Failed { id, error: DbError::Cancelled, cancelled: true });
                return Next::Wait;
            }
            s.io.send(DbEvent::Started { id, index });
        }
        let cap = if index == last { max_rows } else { None };
        let request = datarig_core::sql::plan::mssql::request(sql);
        // Manual commit: a transaction opens right before a statement that may write, while none
        // is (a plan's measure opens and rolls back one of its own).
        let opens_here = opens.is_some_and(|o| o.get(index).copied().unwrap_or(false));
        if opens_here
            && request.is_none()
            && !s.tx_open()
            && let Err(next) = s.begin(id, index).await
        {
            return next;
        }
        // The plan action's text: three batches of the driver's own.
        let ran = match request {
            Some(req) => plan::run(s, id, index, index == last, req).await,
            None => {
                let shape = Shape { last: index == last, paging, skip: None };
                statement(s, id, index, shape, sql, cap).await
            }
        };
        if let Ran::Stop(next) = ran {
            return next;
        }
    }
    Next::Wait
}

/// `Resume`: statement `sql` run again (only one the app may run again,
/// [`datarig_core::sql::risk::mssql::repeatable`]), its first `skip` rows read and dropped, then
/// answered as the last statement of a run is, its cap counted past the rows skipped. Refused
/// while a transaction is open: a failure of its own could roll the transaction back.
pub(crate) async fn resume(
    s: &mut Served,
    id: u64,
    sql: &str,
    skip: u64,
    paging: PagingMode,
    max_rows: Option<u64>,
) -> Next {
    let refused = match datarig_core::sql::risk::mssql::repeatable(sql) {
        Err(why) => Some(DbError::NotRepeatable(why)),
        Ok(()) if s.tx_open() => Some(DbError::TxWouldRollBack),
        Ok(()) => None,
    };
    if let Some(error) = refused {
        s.io.send(DbEvent::Failed { id, error, cancelled: false });
        return Next::Wait;
    }
    let shape = Shape { last: true, paging, skip: Some(skip) };
    match statement(s, id, 0, shape, sql, max_rows).await {
        Ran::Went => Next::Wait,
        Ran::Stop(next) => next,
    }
}

/// How a statement stands in its run.
#[derive(Clone, Copy)]
struct Shape {
    /// The run's answer is its.
    last: bool,
    paging: PagingMode,
    /// A `Resume`'s: the rows the app has already, read and dropped before its first page.
    skip: Option<u64>,
}

/// Runs statement `index` of run `id` (`shape`), the last one described first when it reads one
/// table ([`origins`]; not again for a `Resume`, whose columns the app has).
async fn statement(s: &mut Served, id: u64, index: usize, shape: Shape, sql: &str, max_rows: Option<u64>) -> Ran {
    let last = shape.last;
    s.textsize_before(sql);
    s.implicit_before(sql);
    let described = match last && shape.skip.is_none() && origins::wanted(sql) {
        false => None,
        true => match split(origins::described(&mut s.conn, &s.io, sql).await) {
            Ok(described) => described,
            Err(read) => return broke(s, id, sql, read).await,
        },
    };
    let start = Instant::now();
    let at = (id, index, start);
    // Paged without holding: only outside a transaction (a result read inside one is held), and
    // only while the session is known not to open one for the statement itself
    // (`IMPLICIT_TRANSACTIONS`).
    // A batch of several statements is held as before: its later result sets come once its
    // first is read to its end, and stopping its request would lose them.
    let release = last
        && shape.paging == PagingMode::NoHold
        && !s.tx_open()
        && s.io.implicit == Some(false)
        && one_statement(sql);
    let how = How { last, release, skip: shape.skip.unwrap_or(0) };
    match response(&mut s.conn, &mut s.io, at, how, sql, max_rows, described.as_ref()).await {
        Response::Ended { info, answer } => {
            s.tx_after_ran(id, sql);
            s.textsize_after(sql);
            s.implicit_after(sql);
            let levels = s.levels_after(sql).await;
            if let Some(info) = info {
                s.io.send(DbEvent::Info { id, index, info });
            }
            s.io.send(answer(start.elapsed()));
            match levels {
                Ok(()) => Ran::Went,
                Err(error) => {
                    s.io.send(DbEvent::Lost { error });
                    Ran::Stop(Next::End)
                }
            }
        }
        Response::Capped { columns, rows } => {
            // A read: the rest of its response is stopped.
            if s.stop(id, &DbError::Closed).await.is_none() {
                return Ran::Stop(Next::End);
            }
            s.io.send(DbEvent::Page { id, columns: Some(columns), rows, more: false, elapsed: start.elapsed() });
            Ran::Went
        }
        Response::Released { columns, rows, info } => {
            // A read paged without holding: the rest of its response is stopped, and with it the
            // request, before the page says more follow.
            if s.stop(id, &DbError::Closed).await.is_none() {
                return Ran::Stop(Next::End);
            }
            if let Some(info) = info {
                s.io.send(DbEvent::Info { id, index, info });
            }
            s.io.send(DbEvent::Released { id });
            s.io.send(DbEvent::Page { id, columns: Some(columns), rows, more: true, elapsed: start.elapsed() });
            Ran::Went
        }
        Response::Held(held) => Ran::Stop(held_end(s, id, index, sql, *held).await),
        Response::Broke(read) => broke(s, id, sql, read).await,
    }
}

/// What a statement's response came to, read with the connection borrowed.
enum Response {
    /// Read to its end: what the server said beside, and the statement's answer (given how long
    /// it took).
    Ended { info: Option<StatementInfo>, answer: Box<dyn FnOnce(Duration) -> DbEvent + Send> },
    /// A read whose result reached its cap: the rest of its response is to be stopped.
    Capped { columns: Vec<ColumnMeta>, rows: Vec<Vec<Cell>> },
    /// A read paged without holding whose result has more rows than its first page: the rest of
    /// its response is to be stopped.
    Released { columns: Vec<ColumnMeta>, rows: Vec<Vec<Cell>>, info: Option<StatementInfo> },
    /// Its result was held, and ended.
    Held(Box<Held>),
    /// It failed or was stopped, its stream dropped.
    Broke(Read<std::convert::Infallible>),
}

/// How a statement's response is read ([`response`]).
#[derive(Clone, Copy)]
struct How {
    /// The run's answer is its.
    last: bool,
    /// A plain read's result with more rows than a page is released, not held.
    release: bool,
    /// Rows read and dropped before the first page (a `Resume`'s).
    skip: u64,
}

/// Rows of the current result set read and dropped, up to `skip`: `Some(next)` when the result
/// set ended first (`next`: the columns of the next one, if one followed).
async fn skipped(io: &Io, stream: &mut QueryStream<'_>, skip: u64) -> Read<Option<Option<Vec<ColumnMeta>>>> {
    for _ in 0..skip {
        match item(io, stream).await {
            Read::Got(Item::Row(_)) => {}
            Read::Got(Item::Set(columns)) => return Read::Got(Some(Some(columns))),
            Read::Got(Item::End) => return Read::Got(Some(None)),
            Read::Stopped => return Read::Stopped,
            Read::Failed(e) => return Read::Failed(e),
        }
    }
    Read::Got(None)
}

/// Sends statement `index` of run `id` and reads its response (see the module's docs); its
/// result's columns are given the origins `described` names.
async fn response(
    conn: &mut crate::connect::Conn,
    io: &mut Io,
    (id, index, start): (u64, usize, Instant),
    How { last, release, skip }: How,
    sql: &str,
    max_rows: Option<u64>,
    described: Option<&origins::Described>,
) -> Response {
    let mut stream = match io.watched(conn.simple_query(sql)).await {
        Watched::Done(Ok(stream)) => stream,
        Watched::Done(Err(e)) => return Response::Broke(Read::Failed(e)),
        Watched::Stopped => return Response::Broke(Read::Stopped),
    };
    // The first item: the first result set's columns, or the end of a response without one.
    let columns = match split(item(io, &mut stream).await) {
        Ok(Item::Set(mut columns)) => {
            if let Some(d) = described {
                d.attach(&mut columns);
            }
            columns
        }
        Ok(Item::End | Item::Row(_)) => {
            let (counts, messages) = (stream.take_counts(), stream.take_messages());
            let outcome = match counts.is_empty() {
                true => Outcome::Command(keyword(sql)),
                false => Outcome::Affected(counts.iter().sum()),
            };
            let answer: Box<dyn FnOnce(Duration) -> DbEvent + Send> = match last {
                true => Box::new(move |elapsed| DbEvent::Done { id, outcome, elapsed }),
                false => Box::new(move |elapsed| DbEvent::Finished { id, index, outcome, elapsed }),
            };
            return Response::Ended { info: info(messages, 0), answer };
        }
        Err(read) => return Response::Broke(read),
    };
    let ended = match split(skipped(io, &mut stream, skip).await) {
        Ok(ended) => ended,
        Err(read) => return Response::Broke(read),
    };
    let mut page = match ended {
        // No more rows than were skipped: an empty last page.
        Some(next) => Page { next, ..Page::new(Vec::new()) },
        None => read_page(io, &mut stream, None, max_rows).await,
    };
    if let Some(read) = page.broke.take() {
        // What the server sent before the failure stays: the last statement's as its set 0.
        let rows = page.rows;
        match last {
            true => io.send(DbEvent::SetRows { id, index, set: 0, columns: Some(columns), rows, more: false }),
            false => io.send(DbEvent::StepRows { id, index, columns: Some(columns), rows, more: false }),
        }
        return Response::Broke(read);
    }
    let read = stoppable(sql);
    if last && page.capped && read {
        return Response::Capped { columns, rows: page.rows };
    }
    if last && page.ahead.is_some() && release && read {
        // More rows than a page, not held: the rest is stopped.
        let info = info(stream.take_messages(), 0);
        return Response::Released { columns, rows: page.rows, info };
    }
    if last && page.ahead.is_some() {
        // More rows than a page: held.
        if let Some(info) = info(stream.take_messages(), 0) {
            io.send(DbEvent::Info { id, index, info });
        }
        let shown = page.rows.len() as u64;
        io.send(DbEvent::Page { id, columns: Some(columns), rows: page.rows, more: true, elapsed: start.elapsed() });
        let held = hold(io, (id, index, read), stream, page.ahead, shown, max_rows).await;
        return Response::Held(Box::new(held));
    }
    let mut columns = Some(columns);
    if !last {
        // A statement before the last: read to its end, page by page.
        while page.ahead.is_some() {
            io.send(DbEvent::StepRows { id, index, columns: columns.take(), rows: page.rows, more: true });
            page = read_page(io, &mut stream, page.ahead, None).await;
            if let Some(read) = page.broke.take() {
                io.send(DbEvent::StepRows { id, index, columns: None, rows: page.rows, more: false });
                return Response::Broke(read);
            }
        }
        io.send(DbEvent::StepRows { id, index, columns: columns.take(), rows: page.rows, more: false });
        page.rows = Vec::new();
    }
    // The first result set is read (or the cap of what may not be stopped reached): the rest of
    // the response is read, so that the statement runs to its end (a write with `OUTPUT` is
    // never cut short), its later result sets sent.
    let sets = match split(rest(io, &mut stream, Some((id, index)), page.next).await) {
        Ok(sets) => sets,
        Err(read) => {
            // The last statement's first result set, kept for its answer: what it had stays.
            if let Some(columns) = columns.take().filter(|_| last) {
                io.send(DbEvent::SetRows { id, index, set: 0, columns: Some(columns), rows: page.rows, more: false });
            }
            return Response::Broke(read);
        }
    };
    let info = info(stream.take_messages(), sets);
    let rows = page.rows;
    let command = keyword(sql);
    let answer: Box<dyn FnOnce(Duration) -> DbEvent + Send> = match last {
        true => Box::new(move |elapsed| DbEvent::Page { id, columns, rows, more: false, elapsed }),
        false => Box::new(move |elapsed| DbEvent::Finished { id, index, outcome: Outcome::Command(command), elapsed }),
    };
    Response::Ended { info, answer }
}

/// How a held result ended ([`hold`]).
struct Held {
    /// What the session does next.
    then: Next,
    /// The result's last page, when the app read it to its end (or as far as the response went
    /// before it failed), and when it was asked for.
    last: Option<(Page, Instant)>,
    /// The rest of the response, read (its later result sets sent when the result was read to its
    /// end): how many result sets were dropped, and the server's messages; or why it was not.
    rest: Result<(u32, Vec<String>), Read<std::convert::Infallible>>,
    /// The rest of the response is to be stopped, not read (a read's).
    stop: bool,
}

/// A held result of statement `index`: its next pages as the app asks for them, until it is read
/// to its end, closed, or another command than a peek comes (to be served once the response
/// ended). The rest of the response is read (see `statement`), its later result sets sent once
/// the result was read to its end (dropped when it ended early); a read's (`read`) is stopped
/// when the result ends early, and every statement's when the app dropped the session.
async fn hold(
    io: &mut Io,
    (id, index, read): (u64, usize, bool),
    mut stream: QueryStream<'_>,
    mut ahead: Option<Vec<Cell>>,
    mut shown: u64,
    max_rows: Option<u64>,
) -> Held {
    let (then, mut last) = loop {
        let cmd = match io.recv_or_stop().await {
            Some(Watched::Done(cmd)) => cmd,
            // Cancelled while it waits for the app: its statement is stopped.
            Some(Watched::Stopped) => {
                return Held { then: Next::Wait, last: None, rest: Err(Read::Stopped), stop: false };
            }
            // The app dropped the session: its statement is stopped.
            None => return Held { then: Next::End, last: None, rest: Err(Read::Stopped), stop: false },
        };
        match cmd {
            DbCommand::FetchMore { id: asked } if asked == id => {
                let start = Instant::now();
                let left = max_rows.map(|m| m.saturating_sub(shown));
                let mut page = read_page(io, &mut stream, ahead.take(), left).await;
                if let Some(failed) = page.broke.take() {
                    // The rows read before it are the result's last.
                    return Held { then: Next::Wait, last: Some((page, start)), rest: Err(failed), stop: false };
                }
                shown += page.rows.len() as u64;
                if page.ahead.is_some() {
                    ahead = page.ahead;
                    io.send(DbEvent::Page { id, columns: None, rows: page.rows, more: true, elapsed: start.elapsed() });
                    continue;
                }
                break (Next::Wait, Some((page, start)));
            }
            DbCommand::ClosePortal { id: closed } if closed == id => break (Next::Wait, None),
            other => {
                // A peek is refused at once: served after the response ended, it would end the
                // result (the next fetch an empty last page). A run all the same, whose number is
                // used up in its place. Any other command ends the result.
                let (_, DbCommand::Peek { id: peek, .. }) = other.clone().unwrap_judged() else {
                    break (Next::Serve(other), None);
                };
                if !io.cancelled_before_start(&other) {
                    io.send(DbEvent::Peeked { id: peek, result: Err(DbError::ResultHeld) });
                }
            }
        }
    };
    let capped = last.as_ref().is_some_and(|(p, _)| p.capped);
    if read && (last.is_none() || capped) {
        return Held { then, last, rest: Ok((0, stream.take_messages())), stop: true };
    }
    let (to, next) = match last.as_mut() {
        Some((page, _)) => (Some((id, index)), page.next.take()),
        None => (None, None),
    };
    let rest = split(rest(io, &mut stream, to, next).await).map(|sets| (sets, stream.take_messages()));
    Held { then, last, rest, stop: false }
}

/// The end of a held result ([`Held`]): what it did to the transaction, its last page.
async fn held_end(s: &mut Served, id: u64, index: usize, sql: &str, held: Held) -> Next {
    let (sets, messages) = match held.rest {
        Ok(rest) => rest,
        Err(read) => {
            // Every row of the result the server sent stays: its last page, before the failure.
            if let Some((last, _)) = held.last {
                s.io.send(DbEvent::SetRows { id, index, set: 0, columns: None, rows: last.rows, more: false });
            }
            // The command that ended the result is still served, unless the session ends.
            return match broke(s, id, sql, read).await {
                Ran::Stop(Next::End) => Next::End,
                Ran::Went | Ran::Stop(_) => held.then,
            };
        }
    };
    if held.stop && s.stop(id, &DbError::Closed).await.is_none() {
        return Next::End;
    }
    let levels = match held.stop {
        true => Ok(()),
        false => {
            s.tx_after_ran(id, sql);
            s.levels_after(sql).await
        }
    };
    // Said also when the result ended early (the sets it dropped), before nothing.
    if let Some(info) = info(messages, sets) {
        s.io.send(DbEvent::Info { id, index, info });
    }
    if let Some((last, start)) = held.last {
        s.io.send(DbEvent::Page { id, columns: None, rows: last.rows, more: false, elapsed: start.elapsed() });
    }
    if let Err(error) = levels {
        s.io.send(DbEvent::Lost { error });
        return Next::End;
    }
    held.then
}

/// Whether batch `sql` is one statement as the classifier cuts it, so that its response has one
/// result set at most.
fn one_statement(sql: &str) -> bool {
    datarig_core::sql::risk::mssql::heads(sql).is_some_and(|heads| heads.len() == 1)
}

/// Whether the rest of `sql`'s response may be stopped once its result is not wanted: only a
/// plain read's ([`plain_read`]; a write's would undo the write).
fn stoppable(sql: &str) -> bool {
    plain_read(sql)
}

/// Whether `sql` is a plain read as the classifier judges it: it reads, writes nothing, calls no
/// function not checked and holds nothing it refuses.
pub(crate) fn plain_read(sql: &str) -> bool {
    let r = Classifier::classify_once(crate::engine::spec().language, sql);
    r.class == Class::Read && r.danger.is_none() && !r.writes && r.unchecked_call.is_none()
}

/// How many transactions are open on the connection (`@@TRANCOUNT`). An answer that is not a
/// number (a session still planning answers with a plan) is no answer: the session's state is
/// not known.
pub(crate) async fn trancount(conn: &mut crate::connect::Conn) -> Result<i32, DbError> {
    let row = numbers(conn, "SELECT @@TRANCOUNT").await?;
    number(&row, 0)
}

/// As [`trancount`], and the session's lock wait (`@@LOCK_TIMEOUT` in milliseconds, -1 for
/// none) in the same round trip.
pub(crate) async fn trancount_and_wait(conn: &mut crate::connect::Conn) -> Result<(i32, i32), DbError> {
    let row = numbers(conn, "SELECT @@TRANCOUNT, @@LOCK_TIMEOUT").await?;
    Ok((number(&row, 0)?, number(&row, 1)?))
}

/// The number `sql` (a batch of the driver's own) answers in its first row.
pub(crate) async fn one_number(conn: &mut crate::connect::Conn, sql: &str) -> Result<i32, DbError> {
    let row = numbers(conn, sql).await?;
    number(&row, 0)
}

/// The row `sql` (a read of the session's numbers) answers.
async fn numbers(conn: &mut crate::connect::Conn, sql: &str) -> Result<tiberius::Row, DbError> {
    let row = conn
        .simple_query(sql)
        .await
        .map_err(|e| crate::connect::db_error(&e))?
        .into_row()
        .await
        .map_err(|e| crate::connect::db_error(&e))?;
    row.ok_or(DbError::NoResult)
}

/// Number `i` of `row`; anything else is no answer.
fn number(row: &tiberius::Row, i: usize) -> Result<i32, DbError> {
    match row.try_get::<i32, _>(i) {
        Ok(Some(n)) => Ok(n),
        Ok(None) | Err(_) => Err(DbError::NoResult),
    }
}

/// The first word of a statement, upper case (comments before it are skipped).
fn keyword(sql: &str) -> String {
    lex_in(sql, crate::engine::spec().language.sql_dialect().expect("SQL Server language is SQL"))
        .into_iter()
        .find(|t| !t.is_trivia())
        .filter(|t| matches!(t.kind, Tok::Keyword | Tok::Ident))
        .map(|t| t.text(sql).to_ascii_uppercase())
        .unwrap_or_default()
}

mod plan;

#[cfg(test)]
mod tests;
