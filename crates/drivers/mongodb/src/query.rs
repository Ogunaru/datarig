//! Query execution for MongoDB sessions: strict JSON command parsing, read-only allowlisting,
//! `countDocuments` -> `aggregate` translation, cursor paging (`Hold` / `NoHold`, `FetchMore`,
//! `ClosePortal`, `max_rows`), multi-statement runs, and `Reply` RAII guard.

use crate::connect::{CommandError, MongoConn};
use crate::meta::{cursor_id_and_coll, extract_batch, kill_cursor_best_effort};
use crate::session::{MongoCanceller, RunOutcome};
use crate::values::{Projection, ordered_entries_to_doc, ordered_json_to_bson, project_distinct};
use bson::{Bson, Document, doc};
use datarig_core::driver::{
    Cell, ColumnMeta, DbError, DbEvent, Outcome, PagingMode, TxRule, ValueKind,
};
use datarig_core::fault::Fault;
use datarig_core::mongo::parse::{OrderedJson, ParseError, ParsedCommand, parse_command};
use datarig_core::mongo::risk::is_read_only_command;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// RAII guard ensuring every `Execute` command emits exactly one terminal answer (`Page`, `Done`,
/// or `Failed`). If dropped without answering (e.g. early return), emits `DbError::NoResult`.
pub(crate) struct Reply<'a> {
    id: u64,
    events: &'a UnboundedSender<DbEvent>,
    answered: bool,
}

impl<'a> Reply<'a> {
    pub(crate) fn new(id: u64, events: &'a UnboundedSender<DbEvent>) -> Self {
        Self { id, events, answered: false }
    }

    pub(crate) fn page(
        mut self,
        columns: Vec<ColumnMeta>,
        rows: Vec<Vec<Cell>>,
        more: bool,
        elapsed: Duration,
    ) {
        self.answered = true;
        let _ = self.events.send(DbEvent::Page {
            id: self.id,
            columns: Some(columns),
            rows,
            more,
            elapsed,
        });
    }

    pub(crate) fn done(mut self, outcome: Outcome, elapsed: Duration) {
        self.answered = true;
        let _ = self.events.send(DbEvent::Done { id: self.id, outcome, elapsed });
    }

    pub(crate) fn fail(mut self, error: DbError, cancelled: bool) {
        self.answered = true;
        let _ = self.events.send(DbEvent::Failed { id: self.id, error, cancelled });
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        if !self.answered {
            let _ = self.events.send(DbEvent::Failed {
                id: self.id,
                error: DbError::NoResult,
                cancelled: false,
            });
        }
    }
}

/// Active server-side cursor held open between `Execute` (`PagingMode::Hold`) and `FetchMore` /
/// `ClosePortal`.
pub(crate) struct HeldCursor {
    pub(crate) run_id: u64,
    pub(crate) db: String,
    pub(crate) collection: String,
    pub(crate) cursor_id: i64,
    pub(crate) projection: Projection,
    pub(crate) remaining_max_rows: Option<u64>,
    pub(crate) buffered: Vec<Document>,
}

/// Kind of MongoDB command prepared for wire execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreparedKind {
    Find,
    Aggregate,
    CountDocuments,
    Distinct,
    Other,
}

/// A parsed and wire-ready MongoDB command document.
#[derive(Clone, Debug)]
pub(crate) struct PreparedCommand {
    pub(crate) name: String,
    pub(crate) kind: PreparedKind,
    pub(crate) doc: Document,
    pub(crate) effective_max_rows: Option<u64>,
}

/// Translate a parsed MongoDB JSON command into an `OP_MSG`-ready [`PreparedCommand`].
pub(crate) fn prepare_command(
    parsed: &ParsedCommand,
    page_size: usize,
    max_rows: Option<u64>,
    comment: &str,
    default_max_time_ms: Option<u64>,
) -> Result<PreparedCommand, DbError> {
    match parsed.name.as_str() {
        "countDocuments" => prepare_count_documents(parsed, comment, default_max_time_ms),
        "find" => prepare_find(parsed, page_size, max_rows, comment, default_max_time_ms),
        "aggregate" => prepare_aggregate(parsed, page_size, max_rows, comment, default_max_time_ms),
        "distinct" => {
            let mut doc = ordered_entries_to_doc(&parsed.entries)
                .map_err(|e| DbError::Settings(Fault::other(e)))?;
            if !doc.contains_key("comment") {
                doc.insert("comment", comment);
            }
            if let Some(ms) = default_max_time_ms
                && !doc.contains_key("maxTimeMS")
            {
                doc.insert("maxTimeMS", ms as i64);
            }
            Ok(PreparedCommand {
                name: parsed.name.clone(),
                kind: PreparedKind::Distinct,
                doc,
                effective_max_rows: max_rows,
            })
        }
        _ => {
            let mut doc = ordered_entries_to_doc(&parsed.entries)
                .map_err(|e| DbError::Settings(Fault::other(e)))?;
            if let Some(ms) = default_max_time_ms
                && !doc.contains_key("maxTimeMS")
            {
                doc.insert("maxTimeMS", ms as i64);
            }
            Ok(PreparedCommand {
                name: parsed.name.clone(),
                kind: PreparedKind::Other,
                doc,
                effective_max_rows: max_rows,
            })
        }
    }
}

/// Translate `countDocuments` into an `aggregate` pipeline command since MongoDB wire protocol
/// has no native `countDocuments` command.
pub(crate) fn prepare_count_documents(
    parsed: &ParsedCommand,
    comment: &str,
    default_max_time_ms: Option<u64>,
) -> Result<PreparedCommand, DbError> {
    let coll = parsed
        .target
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DbError::Settings(Fault::other("countDocuments requires a collection name string")))?;

    let mut pipeline: Vec<Bson> = Vec::new();
    let filter_entry = match (parsed.get("filter"), parsed.get("query")) {
        (Some(_), Some(_)) => {
            return Err(DbError::Settings(Fault::other(
                "countDocuments cannot specify both 'filter' and 'query'",
            )));
        }
        (Some(v), None) => Some(("filter", v)),
        (None, Some(v)) => Some(("query", v)),
        (None, None) => None,
    };
    let match_doc = match filter_entry {
        Some((field, filter_val)) => {
            match ordered_json_to_bson(filter_val).map_err(|e| DbError::Settings(Fault::other(e)))? {
                Bson::Document(d) => d,
                _ => return Err(DbError::Settings(Fault::other(format!("countDocuments.{field} must be a JSON object")))),
            }
        }
        None => Document::new(),
    };
    pipeline.push(Bson::Document(doc! { "$match": match_doc }));

    if let Some(skip_val) = parsed.get("skip") {
        let skip = skip_val
            .as_i64()
            .filter(|&n| n >= 0)
            .ok_or_else(|| DbError::Settings(Fault::other("countDocuments.skip must be a non-negative integer")))?;
        pipeline.push(Bson::Document(doc! { "$skip": skip }));
    }
    if let Some(limit_val) = parsed.get("limit") {
        let limit = limit_val
            .as_i64()
            .filter(|&n| n >= 0)
            .ok_or_else(|| DbError::Settings(Fault::other("countDocuments.limit must be a non-negative integer")))?;
        pipeline.push(Bson::Document(doc! { "$limit": limit }));
    }
    pipeline.push(Bson::Document(doc! { "$group": { "_id": 1i32, "n": { "$sum": 1i32 } } }));

    let mut cmd = doc! {
        "aggregate": coll,
        "pipeline": pipeline,
        "cursor": {},
    };
    for forward in ["hint", "collation", "maxTimeMS", "comment"] {
        if let Some(v) = parsed.get(forward) {
            let bson_v = ordered_json_to_bson(v).map_err(|e| DbError::Settings(Fault::other(e)))?;
            cmd.insert(forward, bson_v);
        }
    }
    if !cmd.contains_key("comment") {
        cmd.insert("comment", comment);
    }
    if let Some(ms) = default_max_time_ms
        && !cmd.contains_key("maxTimeMS")
    {
        cmd.insert("maxTimeMS", ms as i64);
    }

    Ok(PreparedCommand {
        name: "countDocuments".to_string(),
        kind: PreparedKind::CountDocuments,
        doc: cmd,
        effective_max_rows: None,
    })
}

fn prepare_find(
    parsed: &ParsedCommand,
    page_size: usize,
    max_rows: Option<u64>,
    comment: &str,
    default_max_time_ms: Option<u64>,
) -> Result<PreparedCommand, DbError> {
    let mut doc = ordered_entries_to_doc(&parsed.entries).map_err(|e| DbError::Settings(Fault::other(e)))?;
    let user_limit = parsed.get("limit").and_then(OrderedJson::as_u64).filter(|&n| n > 0);
    let effective_max = match (max_rows, user_limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    // If max_rows is tighter than user's limit (or user set none), apply limit so the server
    // stops scanning at max_rows.
    if let Some(cap) = effective_max
        && user_limit.is_none_or(|ul| cap < ul)
    {
        doc.insert("limit", i64::try_from(cap).unwrap_or(i64::MAX));
    }

    if !doc.contains_key("batchSize") {
        let desired = compute_batch_size(page_size, effective_max);
        doc.insert("batchSize", desired);
    }
    if !doc.contains_key("comment") {
        doc.insert("comment", comment);
    }
    if let Some(ms) = default_max_time_ms
        && !doc.contains_key("maxTimeMS")
    {
        doc.insert("maxTimeMS", ms as i64);
    }

    Ok(PreparedCommand {
        name: "find".to_string(),
        kind: PreparedKind::Find,
        doc,
        effective_max_rows: effective_max,
    })
}

fn prepare_aggregate(
    parsed: &ParsedCommand,
    page_size: usize,
    max_rows: Option<u64>,
    comment: &str,
    default_max_time_ms: Option<u64>,
) -> Result<PreparedCommand, DbError> {
    let mut doc = ordered_entries_to_doc(&parsed.entries).map_err(|e| DbError::Settings(Fault::other(e)))?;
    let desired = compute_batch_size(page_size, max_rows);

    match doc.get_document_mut("cursor") {
        Ok(cursor_doc) => {
            if !cursor_doc.contains_key("batchSize") {
                cursor_doc.insert("batchSize", desired);
            }
        }
        Err(_) => {
            doc.insert("cursor", doc! { "batchSize": desired });
        }
    }
    if !doc.contains_key("comment") {
        doc.insert("comment", comment);
    }
    if let Some(ms) = default_max_time_ms
        && !doc.contains_key("maxTimeMS")
    {
        doc.insert("maxTimeMS", ms as i64);
    }

    Ok(PreparedCommand {
        name: "aggregate".to_string(),
        kind: PreparedKind::Aggregate,
        doc,
        effective_max_rows: max_rows,
    })
}

/// Request `page_size + 1` rows when not capped at `<= page_size` so exact-page-boundary results
/// know whether another row follows without an extra `getMore` round-trip.
fn compute_batch_size(page_size: usize, effective_max: Option<u64>) -> i32 {
    let page = page_size.max(1) as u64;
    let target = match effective_max {
        Some(cap) if cap <= page => cap.max(1),
        _ => page.saturating_add(1),
    };
    i32::try_from(target.min(i32::MAX as u64)).unwrap_or(i32::MAX)
}

/// Context passed into query execution functions.
pub(crate) struct ExecCtx<'a> {
    pub(crate) conn: &'a mut MongoConn,
    pub(crate) db: &'a str,
    pub(crate) events: &'a UnboundedSender<DbEvent>,
    pub(crate) canceller: &'a MongoCanceller,
    pub(crate) page_size: usize,
    pub(crate) read_only: bool,
    pub(crate) default_max_time_ms: Option<u64>,
    pub(crate) held: &'a mut Option<HeldCursor>,
}

/// Execute `DbCommand::Execute` statements in order. Returns `Err(DbError)` only when the
/// underlying connection is lost and the session must terminate.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    ctx: &mut ExecCtx<'_>,
    id: u64,
    statements: Vec<String>,
    paging: PagingMode,
    tx: TxRule,
    max_rows: Option<u64>,
) -> Result<(), DbError> {
    let reply = Reply::new(id, ctx.events);

    // Close any previously held cursor before starting a new Execute.
    close_held(ctx.conn, ctx.held).await;

    if matches!(tx, TxRule::Manual { .. }) {
        reply.fail(DbError::NotSupported, false);
        return Ok(());
    }

    if statements.is_empty() {
        reply.done(Outcome::Command("empty".to_string()), Duration::ZERO);
        return Ok(());
    }

    // Parse and validate every statement upfront (especially read-only allowlist) before sending
    // anything over the wire.
    let mut parsed_list = Vec::with_capacity(statements.len());
    for raw in &statements {
        let parsed = match parse_command(raw) {
            Ok(p) => p,
            Err(e) => {
                reply.fail(parse_error_to_db_error(e), false);
                return Ok(());
            }
        };
        if ctx.read_only && !is_read_only_command(&parsed) {
            reply.fail(DbError::ReadWriteRefused, false);
            return Ok(());
        }
        parsed_list.push(parsed);
    }

    let multi = parsed_list.len() > 1;
    let last_idx = parsed_list.len() - 1;

    for (idx, parsed) in parsed_list.iter().enumerate() {
        if ctx.canceller.is_cancelled() {
            reply.fail(DbError::Cancelled, true);
            return Ok(());
        }
        if multi {
            let _ = ctx.events.send(DbEvent::Started { id, index: idx });
        }

        let is_last = idx == last_idx;
        let stmt_max = if is_last { max_rows } else { None };
        let comment = format!("datarig-{}-{id}-{idx}", std::process::id());
        let prepared = match prepare_command(parsed, ctx.page_size, stmt_max, &comment, ctx.default_max_time_ms) {
            Ok(p) => p,
            Err(e) => {
                reply.fail(e, false);
                return Ok(());
            }
        };

        let start = Instant::now();
        let outcome = ctx.canceller.run_cancellable(&comment, ctx.conn.run_command(ctx.db, &prepared.doc)).await;
        let cmd_reply = match outcome {
            RunOutcome::Done(Ok(doc)) => doc,
            RunOutcome::Done(Err(err)) => {
                let cancelled = err.is_cancelled() || ctx.canceller.is_cancelled();
                let is_transport = err.is_transport();
                let db_err = if cancelled { DbError::Cancelled } else { err.into_db_error() };
                reply.fail(db_err.clone(), cancelled);
                return if is_transport { Err(db_err) } else { Ok(()) };
            }
            RunOutcome::CancelledLost(err) => {
                reply.fail(DbError::Cancelled, true);
                return Err(err);
            }
        };
        let elapsed = start.elapsed();

        if is_last {
            return finish_last_statement(ctx, reply, id, &prepared, cmd_reply, paging, elapsed).await;
        } else if let Err(err) = finish_intermediate_statement(ctx, id, idx, &prepared, cmd_reply, elapsed).await {
            let cancelled = err.is_cancelled() || ctx.canceller.is_cancelled();
            let is_transport = err.is_transport();
            let db_err = if cancelled { DbError::Cancelled } else { err.into_db_error() };
            reply.fail(db_err.clone(), cancelled);
            return if is_transport { Err(db_err) } else { Ok(()) };
        }
    }

    Ok(())
}

async fn finish_last_statement(
    ctx: &mut ExecCtx<'_>,
    reply: Reply<'_>,
    id: u64,
    prepared: &PreparedCommand,
    cmd_reply: Document,
    paging: PagingMode,
    elapsed: Duration,
) -> Result<(), DbError> {
    if prepared.kind == PreparedKind::CountDocuments {
        if let Some((cursor_id, coll)) = cursor_id_and_coll(&cmd_reply)
            && cursor_id != 0
        {
            kill_cursor_best_effort(ctx.conn, ctx.db, &coll, cursor_id).await;
        }
        let batch = extract_batch(&cmd_reply, "firstBatch");
        let n = batch
            .first()
            .and_then(|d| match d.get("n") {
                Some(Bson::Int32(v)) => Some(i64::from(*v)),
                Some(Bson::Int64(v)) => Some(*v),
                _ => None,
            })
            .unwrap_or(0);
        let col = vec![ColumnMeta::new("n".into(), "int64".into(), ValueKind::Json, None)];
        let cell = crate::values::bson_to_canonical_ejson(&Bson::Int64(n));
        reply.page(col, vec![vec![Some(cell)]], false, elapsed);
        return Ok(());
    }

    if prepared.kind == PreparedKind::Distinct
        && let Ok(values) = cmd_reply.get_array("values")
    {
        let (cols, mut rows) = project_distinct(values);
        if let Some(cap) = prepared.effective_max_rows {
            rows.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        }
        reply.page(cols, rows, false, elapsed);
        return Ok(());
    }

    if let Some((mut cursor_id, coll)) = cursor_id_and_coll(&cmd_reply) {
        let mut docs = extract_batch(&cmd_reply, "firstBatch");
        let page_size = ctx.page_size.max(1);

        // Enforce max_rows strictly before splitting overflow rows.
        let hit_cap = if let Some(cap) = prepared.effective_max_rows {
            let cap_usize = usize::try_from(cap).unwrap_or(usize::MAX);
            if docs.len() >= cap_usize {
                docs.truncate(cap_usize);
                true
            } else {
                false
            }
        } else {
            false
        };

        // Once max_rows is already satisfied by firstBatch, close the server cursor immediately.
        if hit_cap && cursor_id != 0 {
            kill_cursor_best_effort(ctx.conn, ctx.db, &coll, cursor_id).await;
            cursor_id = 0;
        }

        let mut overflow_buf = Vec::new();
        if docs.len() > page_size {
            overflow_buf = docs.split_off(page_size);
        }

        // Compute remaining_max AFTER split_off so buffered overflow rows remain deliverable via FetchMore.
        let remaining_max = prepared.effective_max_rows.map(|cap| cap.saturating_sub(docs.len() as u64));
        let more = !overflow_buf.is_empty() || cursor_id != 0;

        let (projection, columns) = Projection::from_first_batch(&docs, more);
        let rows = projection.project(&docs);

        if more {
            match paging {
                PagingMode::Hold => {
                    *ctx.held = Some(HeldCursor {
                        run_id: id,
                        db: ctx.db.to_string(),
                        collection: coll,
                        cursor_id,
                        projection,
                        remaining_max_rows: remaining_max,
                        buffered: overflow_buf,
                    });
                }
                PagingMode::NoHold => {
                    if cursor_id != 0 {
                        kill_cursor_best_effort(ctx.conn, ctx.db, &coll, cursor_id).await;
                    }
                    let _ = ctx.events.send(DbEvent::Released { id });
                }
            }
        }

        reply.page(columns, rows, more, elapsed);
        return Ok(());
    }

    // Write commands returning `n` / `nModified` / `deletedCount` report `Outcome::Affected`.
    if is_write_command_name(&prepared.name) {
        let affected = cmd_reply
            .get_i64("n")
            .ok()
            .or_else(|| cmd_reply.get_i32("n").ok().map(i64::from))
            .and_then(|n| u64::try_from(n).ok());
        let outcome = match affected {
            Some(n) => Outcome::Affected(n),
            None => Outcome::Command(prepared.name.clone()),
        };
        reply.done(outcome, elapsed);
        return Ok(());
    }

    // Non-cursor read commands (collStats, dbStats, buildInfo, hello, etc.): show reply document as 1 row.
    let docs = vec![cmd_reply];
    let (projection, columns) = Projection::from_first_batch(&docs, false);
    let rows = projection.project(&docs);
    reply.page(columns, rows, false, elapsed);
    Ok(())
}

async fn finish_intermediate_statement(
    ctx: &mut ExecCtx<'_>,
    id: u64,
    index: usize,
    prepared: &PreparedCommand,
    cmd_reply: Document,
    elapsed: Duration,
) -> Result<(), CommandError> {
    if let Some((mut cursor_id, coll)) = cursor_id_and_coll(&cmd_reply) {
        let first_batch = extract_batch(&cmd_reply, "firstBatch");
        let (projection, columns) = Projection::from_first_batch(&first_batch, cursor_id != 0);
        let rows = projection.project(&first_batch);
        let _ = ctx.events.send(DbEvent::StepRows {
            id,
            index,
            columns: Some(columns),
            rows,
            more: cursor_id != 0,
        });

        while cursor_id != 0 {
            let more_cmd = doc! { "getMore": cursor_id, "collection": &coll, "batchSize": ctx.page_size.max(1) as i32 };
            let more_reply = match ctx.conn.run_command(ctx.db, &more_cmd).await {
                Ok(r) => r,
                Err(e) => {
                    if !e.is_transport() {
                        kill_cursor_best_effort(ctx.conn, ctx.db, &coll, cursor_id).await;
                    }
                    return Err(e);
                }
            };
            let batch = extract_batch(&more_reply, "nextBatch");
            cursor_id = cursor_id_and_coll(&more_reply).map(|(cid, _)| cid).unwrap_or(0);
            let rows = projection.project(&batch);
            let _ = ctx.events.send(DbEvent::StepRows {
                id,
                index,
                columns: None,
                rows,
                more: cursor_id != 0,
            });
        }
    }

    let outcome = if is_write_command_name(&prepared.name)
        && let Some(n) = cmd_reply
            .get_i64("n")
            .ok()
            .or_else(|| cmd_reply.get_i32("n").ok().map(i64::from))
            .and_then(|v| u64::try_from(v).ok())
    {
        Outcome::Affected(n)
    } else {
        Outcome::Command(prepared.name.clone())
    };
    let _ = ctx.events.send(DbEvent::Finished { id, index, outcome, elapsed });
    Ok(())
}

/// Fetch the next page from an active held cursor (`DbCommand::FetchMore { id }`).
pub(crate) async fn fetch_more(ctx: &mut ExecCtx<'_>, id: u64) -> Result<(), DbError> {
    let start = Instant::now();
    let Some(mut held) = ctx.held.take() else {
        let _ = ctx.events.send(DbEvent::Page {
            id,
            columns: None,
            rows: Vec::new(),
            more: false,
            elapsed: Duration::ZERO,
        });
        return Ok(());
    };

    if held.run_id != id {
        // Stale FetchMore for a different result: keep current held cursor and answer empty last page.
        *ctx.held = Some(held);
        let _ = ctx.events.send(DbEvent::Page {
            id,
            columns: None,
            rows: Vec::new(),
            more: false,
            elapsed: Duration::ZERO,
        });
        return Ok(());
    }

    let page_size = ctx.page_size.max(1);
    let max_this_page = match held.remaining_max_rows {
        Some(0) => {
            kill_cursor_best_effort(ctx.conn, &held.db, &held.collection, held.cursor_id).await;
            let _ = ctx.events.send(DbEvent::Page {
                id,
                columns: None,
                rows: Vec::new(),
                more: false,
                elapsed: start.elapsed(),
            });
            return Ok(());
        }
        Some(rem) => page_size.min(usize::try_from(rem).unwrap_or(usize::MAX)),
        None => page_size,
    };

    let mut page_docs: Vec<Document> = Vec::with_capacity(max_this_page);
    if !held.buffered.is_empty() {
        let take = max_this_page.min(held.buffered.len());
        page_docs.extend(held.buffered.drain(..take));
    }

    while page_docs.len() < max_this_page && held.cursor_id != 0 {
        let needed = (max_this_page - page_docs.len()) as u64;
        let ask = match held.remaining_max_rows {
            Some(rem) if rem <= (page_docs.len() as u64 + needed) => needed.max(1),
            _ => needed.saturating_add(1),
        };
        let batch_size = i32::try_from(ask.min(i32::MAX as u64)).unwrap_or(i32::MAX);
        let cmd = doc! {
            "getMore": held.cursor_id,
            "collection": &held.collection,
            "batchSize": batch_size,
        };
        let reply = match ctx.conn.run_command(&held.db, &cmd).await {
            Ok(r) => r,
            Err(e) => {
                let is_transport = e.is_transport();
                let db_err = e.into_db_error();
                let _ = ctx.events.send(DbEvent::Failed { id, error: db_err.clone(), cancelled: false });
                return if is_transport { Err(db_err) } else { Ok(()) };
            }
        };
        let mut batch = extract_batch(&reply, "nextBatch");
        held.cursor_id = cursor_id_and_coll(&reply).map(|(cid, _)| cid).unwrap_or(0);
        if batch.is_empty() {
            continue;
        }
        let room = max_this_page - page_docs.len();
        if batch.len() > room {
            let extra = batch.split_off(room);
            page_docs.extend(batch);
            held.buffered.extend(extra);
        } else {
            page_docs.extend(batch);
        }
    }

    if let Some(rem) = held.remaining_max_rows.as_mut() {
        *rem = rem.saturating_sub(page_docs.len() as u64);
    }

    let hit_cap = held.remaining_max_rows == Some(0);
    if hit_cap {
        held.buffered.clear();
        if held.cursor_id != 0 {
            kill_cursor_best_effort(ctx.conn, &held.db, &held.collection, held.cursor_id).await;
            held.cursor_id = 0;
        }
    }

    let more = !held.buffered.is_empty() || held.cursor_id != 0;
    let rows = held.projection.project(&page_docs);
    if more {
        *ctx.held = Some(held);
    }

    let _ = ctx.events.send(DbEvent::Page {
        id,
        columns: None,
        rows,
        more,
        elapsed: start.elapsed(),
    });
    Ok(())
}

/// Close the active held cursor if any (sending `killCursors` best-effort).
pub(crate) async fn close_held(conn: &mut MongoConn, held: &mut Option<HeldCursor>) {
    if let Some(cursor) = held.take()
        && cursor.cursor_id != 0
    {
        kill_cursor_best_effort(conn, &cursor.db, &cursor.collection, cursor.cursor_id).await;
    }
}

/// Close the active held cursor only if its `run_id` matches `id` (`DbCommand::ClosePortal`).
pub(crate) async fn close_portal(conn: &mut MongoConn, held: &mut Option<HeldCursor>, id: u64) {
    if held.as_ref().is_some_and(|h| h.run_id == id) {
        close_held(conn, held).await;
    }
}

fn is_write_command_name(name: &str) -> bool {
    matches!(name, "insert" | "update" | "delete" | "findAndModify" | "bulkWrite")
}

fn parse_error_to_db_error(e: ParseError) -> DbError {
    let msg = match e {
        ParseError::Empty => "empty MongoDB command".to_string(),
        ParseError::TooLarge => "MongoDB command exceeds maximum size".to_string(),
        ParseError::TooDeep => "MongoDB command exceeds maximum nesting depth".to_string(),
        ParseError::InvalidJson(s) => format!("invalid JSON command: {s}"),
        ParseError::NotObject => "MongoDB command must be a JSON object".to_string(),
        ParseError::EmptyObject => "MongoDB command object cannot be empty".to_string(),
        ParseError::DuplicateKey(k) => format!("duplicate key '{k}' in MongoDB command"),
    };
    DbError::Settings(Fault::other(msg))
}

#[cfg(test)]
mod tests;
