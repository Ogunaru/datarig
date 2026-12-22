//! MongoDB session loops (`SessionRole::Query` and `SessionRole::Meta`) and out-of-band
//! cancellation via `currentOp` + `killOp`.

use crate::connect::{self, CommandError, MongoConn};
use crate::meta;
use crate::query::{self, ExecCtx, HeldCursor};
use crate::target::Target;
use bson::{Bson, doc};
use datarig_core::driver::{CancelMark, Canceller, DbCommand, DbError, DbEvent, SessionRole};
use datarig_core::transport::DialerRef;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// Grace period to wait for the server to answer a cancelled command after issuing `killOp`.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Connection parameters saved so [`MongoCanceller`] can open an out-of-band connection to issue
/// `currentOp` + `killOp` when cancelling an in-flight command.
pub(crate) struct CancelContext {
    pub(crate) target: Target,
    pub(crate) dialer: Option<DialerRef>,
    pub(crate) app_name: String,
}

/// Canceller shared between the UI's [`Session`] handle and the driver's background task.
pub(crate) struct MongoCanceller {
    mark: CancelMark,
    wake: Notify,
    active_comment: Mutex<Option<String>>,
    cancel_ctx: Mutex<Option<Arc<CancelContext>>>,
}

impl MongoCanceller {
    pub(crate) fn new() -> Self {
        Self {
            mark: CancelMark::default(),
            wake: Notify::new(),
            active_comment: Mutex::new(None),
            cancel_ctx: Mutex::new(None),
        }
    }

    pub(crate) fn set_context(&self, ctx: CancelContext) {
        *self.cancel_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(ctx));
    }

    pub(crate) fn mark(&self) -> &CancelMark {
        &self.mark
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.mark.asked()
    }

    fn set_active_comment(&self, comment: Option<String>) {
        *self.active_comment.lock().unwrap_or_else(|e| e.into_inner()) = comment;
    }

    /// Run a server command future while watching for cancellation. If cancelled mid-flight,
    /// waits briefly for the server's `Interrupted` reply (triggered by out-of-band `killOp`) so
    /// the connection can stay synchronized; if the server does not answer within
    /// [`CANCEL_GRACE`], returns [`RunOutcome::CancelledLost`] so the session tears down cleanly.
    pub(crate) async fn run_cancellable<T, Fut>(
        &self,
        comment: &str,
        fut: Fut,
    ) -> RunOutcome<T>
    where
        Fut: Future<Output = Result<T, CommandError>>,
    {
        self.set_active_comment(Some(comment.to_string()));
        tokio::pin!(fut);

        let res = tokio::select! {
            r = &mut fut => {
                self.set_active_comment(None);
                return RunOutcome::Done(r);
            }
            _ = self.wait_cancelled() => {
                // Cancel triggered while in flight; wait briefly for killOp's server response.
                match tokio::time::timeout(CANCEL_GRACE, &mut fut).await {
                    Ok(r) => RunOutcome::Done(r),
                    Err(_) => RunOutcome::CancelledLost(DbError::Closed),
                }
            }
        };
        self.set_active_comment(None);
        res
    }

    async fn wait_cancelled(&self) {
        loop {
            if self.mark.asked() {
                return;
            }
            self.wake.notified().await;
        }
    }

    fn spawn_kill_op(&self) {
        let comment = self.active_comment.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let ctx = self.cancel_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (Some(comment), Some(ctx)) = (comment, ctx) else { return };

        tokio::spawn(async move {
            let cancel_app = format!("{}-cancel", ctx.app_name);
            let Ok(Ok(mut conn)) =
                tokio::time::timeout(Duration::from_secs(5), connect::open(&ctx.target, ctx.dialer.as_ref(), &cancel_app)).await
            else {
                return;
            };
            let opids = find_opids_by_comment(&mut conn, &comment).await;
            for opid in opids {
                let _ = conn.run_command_unchecked("admin", &doc! { "killOp": 1i32, "op": opid }).await;
            }
        });
    }
}

impl Canceller for MongoCanceller {
    fn cancel(&self, run: u64) {
        if self.mark.ask(run) {
            self.wake.notify_waiters();
            self.spawn_kill_op();
        }
    }
}

/// Outcome of running a cancellable command.
pub(crate) enum RunOutcome<T> {
    Done(Result<T, CommandError>),
    CancelledLost(DbError),
}

async fn find_opids_by_comment(conn: &mut MongoConn, comment: &str) -> Vec<Bson> {
    // Preferred MongoDB 3.6+ `$currentOp` aggregation on `admin`.
    let agg = doc! {
        "aggregate": 1i32,
        "pipeline": [
            { "$currentOp": { "allUsers": false, "idleConnections": false } },
            { "$match": { "command.comment": comment } },
        ],
        "cursor": {},
    };
    if let Ok(reply) = conn.run_command("admin", &agg).await {
        let docs = meta::extract_batch(&reply, "firstBatch");
        let ops: Vec<Bson> = docs.into_iter().filter_map(|d| d.get("opid").cloned()).collect();
        if !ops.is_empty() {
            return ops;
        }
    }

    // Fallback: legacy `currentOp` command on `admin`.
    let legacy = doc! { "currentOp": 1i32, "command.comment": comment };
    if let Ok(reply) = conn.run_command("admin", &legacy).await
        && let Ok(inprog) = reply.get_array("inprog")
    {
        return inprog
            .iter()
            .filter_map(Bson::as_document)
            .filter_map(|d| d.get("opid").cloned())
            .collect();
    }
    Vec::new()
}

/// Serve commands for a connected MongoDB session until the app closes it or the connection is lost.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve(
    mut conn: MongoConn,
    role: SessionRole,
    active_db: String,
    page_size: usize,
    read_only: bool,
    default_max_time_ms: Option<u64>,
    events: UnboundedSender<DbEvent>,
    mut rx: UnboundedReceiver<DbCommand>,
    canceller: Weak<MongoCanceller>,
) {
    match role {
        SessionRole::Meta => {
            // Immediately push initial Schemas and Catalog right after Connected (matching PG/MySQL/MSSQL).
            let schemas = meta::load_schemas(&mut conn, &active_db).await;
            let lost = matches!(&schemas, Err(DbError::Closed | DbError::Connection(_)));
            let _ = events.send(DbEvent::Schemas(schemas));
            if lost {
                let _ = events.send(DbEvent::Lost { error: DbError::Closed });
                return;
            }
            let catalog = meta::load_catalog(&mut conn, &active_db).await;
            let _ = events.send(DbEvent::Catalog(catalog));

            while let Some(raw_cmd) = rx.recv().await {
                let (_, cmd) = raw_cmd.unwrap_judged();
                match cmd {
                    DbCommand::LoadSchemas => {
                        let res = meta::load_schemas(&mut conn, &active_db).await;
                        let lost_err = transport_loss(&res);
                        let _ = events.send(DbEvent::Schemas(res));
                        if let Some(err) = lost_err {
                            let _ = events.send(DbEvent::Lost { error: err });
                            return;
                        }
                    }
                    DbCommand::LoadDatabases => {
                        let res = meta::load_schemas(&mut conn, &active_db).await;
                        let lost_err = transport_loss(&res);
                        let _ = events.send(DbEvent::Databases(res));
                        if let Some(err) = lost_err {
                            let _ = events.send(DbEvent::Lost { error: err });
                            return;
                        }
                    }
                    DbCommand::LoadObjects { schema } => {
                        let res = meta::load_objects(&mut conn, &schema).await;
                        let lost_err = transport_loss(&res);
                        let _ = events.send(DbEvent::Objects { schema, result: res });
                        if let Some(err) = lost_err {
                            let _ = events.send(DbEvent::Lost { error: err });
                            return;
                        }
                    }
                    DbCommand::LoadCatalog => {
                        let res = meta::load_catalog(&mut conn, &active_db).await;
                        let lost_err = transport_loss(&res);
                        let _ = events.send(DbEvent::Catalog(res));
                        if let Some(err) = lost_err {
                            let _ = events.send(DbEvent::Lost { error: err });
                            return;
                        }
                    }
                    DbCommand::LoadStructure { schema, table } => {
                        let res = meta::load_structure(&mut conn, &schema, &table).await;
                        let lost_err = transport_loss(&res);
                        let _ = events.send(DbEvent::Structure { schema, table, result: res });
                        if let Some(err) = lost_err {
                            let _ = events.send(DbEvent::Lost { error: err });
                            return;
                        }
                    }
                    other => {
                        let _ = events.send(other.not_supported());
                    }
                }
            }
        }
        SessionRole::Query => {
            let mut held: Option<HeldCursor> = None;
            while let Some(raw_cmd) = rx.recv().await {
                let Some(cancel_arc) = canceller.upgrade() else {
                    break;
                };
                if raw_cmd.cancelled_before_start(cancel_arc.mark(), &events) {
                    continue;
                }
                let (_, cmd) = raw_cmd.unwrap_judged();
                match cmd {
                    DbCommand::Execute { id, statements, paging, tx, max_rows } => {
                        let mut ctx = ExecCtx {
                            conn: &mut conn,
                            db: &active_db,
                            events: &events,
                            canceller: &cancel_arc,
                            page_size,
                            read_only,
                            default_max_time_ms,
                            held: &mut held,
                        };
                        if let Err(loss) = query::execute(&mut ctx, id, statements, paging, tx, max_rows).await {
                            let _ = events.send(DbEvent::Lost { error: loss });
                            return;
                        }
                    }
                    DbCommand::FetchMore { id } => {
                        let mut ctx = ExecCtx {
                            conn: &mut conn,
                            db: &active_db,
                            events: &events,
                            canceller: &cancel_arc,
                            page_size,
                            read_only,
                            default_max_time_ms,
                            held: &mut held,
                        };
                        if let Err(loss) = query::fetch_more(&mut ctx, id).await {
                            let _ = events.send(DbEvent::Lost { error: loss });
                            return;
                        }
                    }
                    DbCommand::ClosePortal { id } => {
                        query::close_portal(&mut conn, &mut held, id).await;
                    }
                    other => {
                        let _ = events.send(other.not_supported());
                    }
                }
            }
            // Session dropped by caller: close any held server cursor cleanly.
            query::close_held(&mut conn, &mut held).await;
        }
        SessionRole::Monitor => {}
    }
}

fn transport_loss<T>(res: &Result<T, DbError>) -> Option<DbError> {
    match res {
        Err(e @ (DbError::Closed | DbError::Connection(_) | DbError::Tls(_) | DbError::Transport(_))) => {
            Some(e.clone())
        }
        _ => None,
    }
}
