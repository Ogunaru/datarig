//! [`MongoDriver`]: implements [`datarig_core::driver::Driver`] for standalone MongoDB, replica
//! sets, and MongoDB Atlas (`mongodb+srv://`).

use crate::connect::{self, CONNECT_GUARD};
use crate::engine::{ENGINES, capabilities, check_read_only, facts_of, identity};
use crate::read_only;
use crate::session::{self, CancelContext, MongoCanceller};
use crate::target::Target;
use datarig_core::driver::{
    Capabilities, ConnectOptions, DbCommand, DbError, DbEvent, Driver, PingError, PingInfo, Session, SessionRole,
};
use datarig_core::engine::{EngineId, OpenVerdict, ReadOnlyProof};
use datarig_core::fault::Fault;
use datarig_core::panics::caught;
use datarig_core::profile::ConnectionConfig;
use datarig_core::transport::DialerRef;
use futures::FutureExt;
use futures::future::BoxFuture;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The pure-Rust MongoDB & MongoDB Atlas driver.
#[derive(Clone, Copy, Debug, Default)]
pub struct MongoDriver;

impl Driver for MongoDriver {
    fn capabilities(&self) -> Capabilities {
        capabilities()
    }

    fn engines(&self) -> &'static [EngineId] {
        ENGINES
    }

    fn connect(
        &self,
        cfg: &ConnectionConfig,
        role: SessionRole,
        opts: ConnectOptions,
        events: UnboundedSender<DbEvent>,
    ) -> Session {
        let (tx, rx) = unbounded_channel();
        let cfg = cfg.clone();
        let canceller = Arc::new(MongoCanceller::new());
        let held = Arc::downgrade(&canceller);

        tokio::spawn(async move {
            let connected = AtomicBool::new(false);
            let fut = run_session(&cfg, role, opts, events.clone(), rx, held, &connected);
            if AssertUnwindSafe(caught(fut)).catch_unwind().await.is_err() {
                let error = internal_error();
                let _ = events.send(match connected.load(Ordering::SeqCst) {
                    true => DbEvent::Lost { error },
                    false => DbEvent::ConnectFailed { error, auth: false },
                });
            }
        });

        Session::new(self.capabilities(), role, tx, canceller)
    }

    fn ping(
        &self,
        cfg: &ConnectionConfig,
        timeout: Duration,
        dialer: Option<DialerRef>,
    ) -> BoxFuture<'static, Result<PingInfo, PingError>> {
        let cfg = cfg.clone();
        Box::pin(async move {
            let target = Target::from_config(&cfg, dialer.is_some()).map_err(PingError::Failed)?;
            let start = Instant::now();
            let attempt = async {
                let conn = connect::open(&target, dialer.as_ref(), "datarig-ping")
                    .await
                    .map_err(|(e, _)| e)?;
                let facts = facts_of(conn.version_text.as_deref());
                let server_version = conn
                    .version_text
                    .map(|v| format!("MongoDB {v}"))
                    .unwrap_or_else(|| "MongoDB".to_string());
                Ok::<_, DbError>((server_version, conn.encryption, identity(&facts)))
            };

            match AssertUnwindSafe(caught(tokio::time::timeout(timeout, attempt))).catch_unwind().await {
                Ok(Ok(Ok((server_version, encryption, identity)))) => {
                    Ok(PingInfo { server_version, latency: start.elapsed(), encryption, identity })
                }
                Ok(Ok(Err(e))) => Err(PingError::Failed(e)),
                Ok(Err(_)) => Err(PingError::Timeout(timeout)),
                Err(_) => Err(PingError::Failed(internal_error())),
            }
        })
    }
}

fn internal_error() -> DbError {
    DbError::Connection(Fault::other("internal error in the MongoDB driver (it panicked)"))
}

async fn run_session(
    cfg: &ConnectionConfig,
    role: SessionRole,
    opts: ConnectOptions,
    events: UnboundedSender<DbEvent>,
    rx: UnboundedReceiver<DbCommand>,
    canceller: Weak<MongoCanceller>,
    connected: &AtomicBool,
) {
    let failed = |error: DbError, auth: bool| {
        let _ = events.send(DbEvent::ConnectFailed { error, auth });
    };

    if role == SessionRole::Monitor {
        return failed(DbError::NotSupported, false);
    }

    let target = match Target::from_config(cfg, opts.dialer.is_some()) {
        Ok(t) => t,
        Err(e) => return failed(e, false),
    };

    let active_db = target.active_database(opts.context.database.as_deref(), opts.context.schema.as_deref());
    let say_context = !opts.context.is_default();

    let open_fut = async {
        let mut conn = connect::open(&target, opts.dialer.as_ref(), &opts.application_name).await?;
        let facts = facts_of(conn.version_text.as_deref());

        if opts.read_only {
            let proved = read_only::prove(&mut conn).await;
            let proof = match &proved {
                Ok(()) => ReadOnlyProof::Confirmed,
                Err(e) => ReadOnlyProof::Unconfirmed(e.raw().into_owned()),
            };
            if let OpenVerdict::Refused(why) = check_read_only(role, proof) {
                return Err((proved.err().unwrap_or(DbError::ReadOnlyUnchecked(why)), false));
            }
        }

        Ok::<_, (DbError, bool)>((conn, facts))
    };

    let (conn, facts) = match tokio::time::timeout(CONNECT_GUARD, open_fut).await {
        Ok(Ok(opened)) => opened,
        Ok(Err((error, auth))) => return failed(error, auth),
        Err(_) => return failed(DbError::NoAnswer(CONNECT_GUARD), false),
    };

    let Some(cancel_arc) = canceller.upgrade() else {
        // App dropped the session before connect finished.
        return;
    };
    cancel_arc.set_context(CancelContext {
        target: target.clone(),
        dialer: opts.dialer.clone(),
        app_name: opts.application_name.clone(),
    });
    drop(cancel_arc);

    // Strict event ordering: Server -> Encryption -> Connected -> optional Context.
    connected.store(true, Ordering::SeqCst);
    let _ = events.send(DbEvent::Server(Arc::new(facts)));
    let _ = events.send(DbEvent::Encryption(conn.encryption));
    let _ = events.send(DbEvent::Connected);
    if say_context {
        let _ = events.send(DbEvent::Context {
            database: active_db.clone(),
            schemas: vec![active_db.clone()],
        });
    }

    let default_max_time_ms = target
        .socket_timeout
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .filter(|&ms| ms > 0);

    session::serve(
        conn,
        role,
        active_db,
        opts.page_size,
        opts.read_only,
        default_max_time_ms,
        events,
        rx,
        canceller,
    )
    .await;
}
