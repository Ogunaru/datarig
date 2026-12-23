//! Integration tests for `datarig-driver-mongodb` against real MongoDB servers (standalone,
//! replica set, TLS, and optional MongoDB Atlas).
//!
//! Environment variables:
//! - `DATARIG_TEST_MONGO_URL`: e.g. `mongodb://datarig:datarig@127.0.0.1:57017/shop?authSource=admin`
//! - `DATARIG_TEST_MONGO_ADMIN_URL`: e.g. `mongodb://datarig-root:datarig-root@127.0.0.1:57017/admin?authSource=admin`
//! - `DATARIG_TEST_MONGO_RO_URL`: e.g. `mongodb://datarig_ro:datarig_ro@127.0.0.1:57017/shop?authSource=admin`
//! - `DATARIG_TEST_MONGO_TLS_URL`: e.g. `mongodb://datarig:datarig@localhost:57018/shop?authSource=admin`
//! - `DATARIG_TEST_TLS_CERTS`: path to `dev/tls/.fixture`
//! - `DATARIG_TEST_MONGO_RS_URL`: e.g. `mongodb://127.0.0.1:57019/shop?directConnection=true`
//! - `DATARIG_TEST_MONGO_ATLAS_URL`: optional `mongodb+srv://...` Atlas cluster URI
//! - `DATARIG_TEST_DIAL=tcp`: optionally exercise the `Dialer` path via `TcpDialer`
//! - `DATARIG_REQUIRE_MONGO=1` / `DATARIG_REQUIRE_TLS=1`: panic instead of skipping when unset

use datarig_core::driver::structure::RelationKind;
use datarig_core::driver::{
    ConnectOptions, DbCommand, DbError, DbEvent, Driver, Outcome, PagingMode, PingError, Session, SessionRole, TxRule,
    ValueKind,
};
use datarig_core::engine::{EngineId, Fact, ServerFacts};
use datarig_core::profile::ConnectionConfig;
use datarig_core::tls::{Encryption, TlsProblem, Verified};
use datarig_core::transport::{DialerRef, TcpDialer};
use datarig_driver_mongodb::MongoDriver;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn require_env(test: &str, key: &str, require_flag: &str) -> Option<String> {
    if let Some(v) = var(key) {
        return Some(v);
    }
    if var(require_flag).as_deref() == Some("1") {
        panic!("{key} must be set when {require_flag}=1");
    }
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {key} is unset");
    None
}

fn optional_dialer() -> Option<DialerRef> {
    if var("DATARIG_TEST_DIAL").as_deref() == Some("tcp") {
        Some(DialerRef(Arc::new(TcpDialer::default())))
    } else {
        None
    }
}

fn cfg_for(dsn: &str) -> ConnectionConfig {
    ConnectionConfig {
        name: "zz_mongo".into(),
        driver: "mongodb".into(),
        dsn: Some(dsn.to_string()),
        ..ConnectionConfig::default()
    }
}

async fn next_event(rx: &mut UnboundedReceiver<DbEvent>) -> DbEvent {
    tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .expect("event within timeout")
        .expect("channel open")
}

async fn open_session(
    cfg: &ConnectionConfig,
    role: SessionRole,
    opts: ConnectOptions,
) -> Result<(Session, UnboundedReceiver<DbEvent>, Arc<ServerFacts>, Encryption), (DbError, bool)> {
    let (tx, mut rx) = unbounded_channel();
    let session = MongoDriver.connect(cfg, role, opts, tx);
    let facts = match next_event(&mut rx).await {
        DbEvent::Server(f) => f,
        DbEvent::ConnectFailed { error, auth } => return Err((error, auth)),
        other => panic!("expected Server or ConnectFailed first, got {other:?}"),
    };
    let DbEvent::Encryption(enc) = next_event(&mut rx).await else {
        panic!("expected Encryption second");
    };
    assert!(matches!(next_event(&mut rx).await, DbEvent::Connected), "expected Connected third");
    Ok((session, rx, facts, enc))
}

#[tokio::test]
async fn ping_standalone_and_wrong_password() {
    let Some(url) = require_env("ping_standalone_and_wrong_password", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let cfg = cfg_for(&url);
    let info = MongoDriver
        .ping(&cfg, Duration::from_secs(10), optional_dialer())
        .await
        .expect("ping must succeed");
    assert_eq!(info.identity.engine, Fact::Known(EngineId::MongoDb));
    assert!(matches!(info.identity.version, Fact::Known(_)), "version: {:?}", info.identity.version);
    assert!(info.server_version.starts_with("MongoDB "), "server_version: {}", info.server_version);
    assert_eq!(info.encryption, Encryption::Plain);

    // Explicit SCRAM-SHA-1 and SCRAM-SHA-256 authMechanism query parameters must both work.
    for mech in ["SCRAM-SHA-1", "SCRAM-SHA-256"] {
        let sep = if url.contains('?') { '&' } else { '?' };
        let mech_url = format!("{url}{sep}authMechanism={mech}");
        let mech_info = MongoDriver
            .ping(&cfg_for(&mech_url), Duration::from_secs(10), optional_dialer())
            .await
            .unwrap_or_else(|e| panic!("ping with authMechanism={mech} must succeed: {e:?}"));
        assert_eq!(mech_info.identity.engine, Fact::Known(EngineId::MongoDb));
    }

    // Wrong password must fail with AccessDenied.
    let bad_url = url.replace(":datarig@", ":wrong-password-zz@");
    let err = MongoDriver
        .ping(&cfg_for(&bad_url), Duration::from_secs(10), optional_dialer())
        .await
        .expect_err("wrong password must fail");
    assert!(matches!(err, PingError::Failed(DbError::AccessDenied(_))), "got: {err:?}");
}

#[tokio::test]
async fn monitor_role_is_not_supported() {
    let Some(url) = require_env("monitor_role_is_not_supported", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let opts = ConnectOptions::new(50, SessionRole::Monitor, "test");
    let err = open_session(&cfg_for(&url), SessionRole::Monitor, opts).await.err().expect("monitor must fail");
    assert_eq!(err, (DbError::NotSupported, false));
}

#[tokio::test]
async fn meta_introspection_and_structure() {
    let Some(url) = require_env("meta_introspection_and_structure", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let opts = ConnectOptions::new(50, SessionRole::Meta, "test").dialer(optional_dialer());
    let (session, mut rx, facts, enc) = open_session(&cfg_for(&url), SessionRole::Meta, opts)
        .await
        .expect("meta connect");
    assert_eq!(facts.engine(), EngineId::MongoDb);
    assert_eq!(enc, Encryption::Plain);

    // Initial Schemas + Catalog follow Connected automatically on Meta sessions.
    let DbEvent::Schemas(Ok(schemas)) = next_event(&mut rx).await else {
        panic!("expected initial Schemas");
    };
    assert!(schemas.contains(&"shop".to_string()), "schemas: {schemas:?}");
    assert!(schemas.contains(&"datarig".to_string()), "schemas: {schemas:?}");
    assert!(!schemas.contains(&"admin".to_string()), "internal DBs filtered: {schemas:?}");

    let DbEvent::Catalog(Ok(catalog)) = next_event(&mut rx).await else {
        panic!("expected initial Catalog");
    };
    assert!(catalog.relations.iter().any(|r| r.schema == "shop" && r.name == "customers" && !r.is_view));
    assert!(catalog.relations.iter().any(|r| r.schema == "shop" && r.name == "active_customers" && r.is_view));

    // LoadObjects on shop.
    session.send(DbCommand::LoadObjects { schema: "shop".into() });
    let DbEvent::Objects { schema, result: Ok(objs) } = next_event(&mut rx).await else {
        panic!("expected Objects");
    };
    assert_eq!(schema, "shop");
    assert!(objs.tables.contains(&"customers".to_string()));
    assert!(objs.tables.contains(&"events".to_string()));
    assert!(objs.tables.contains(&"validated_orders".to_string()));
    assert!(objs.views.contains(&"active_customers".to_string()));

    // LoadStructure on validated_orders: $jsonSchema validator + unique index + enum_labels.
    session.send(DbCommand::LoadStructure { schema: "shop".into(), table: "validated_orders".into() });
    let DbEvent::Structure { result: Ok(st), .. } = next_event(&mut rx).await else {
        panic!("expected Structure for validated_orders");
    };
    assert_eq!(st.kind, RelationKind::Collection);
    assert!(st.primary_key.as_ref().is_some_and(|pk| pk.name == "_id_"));
    assert!(st.indexes.iter().any(|i| i.name == "ux_validated_orders_no" && i.unique && !i.primary));
    assert_eq!(st.checks.len(), 1);
    assert!(st.checks[0].name.contains("strict/error"));
    let status_col = st.columns.iter().find(|c| c.name == "status").expect("status column");
    assert!(status_col.not_null);
    assert!(status_col.enum_labels.contains(&"paid".to_string()));

    // LoadStructure on events: TTL + compound DESC index + row estimate >= 5000.
    session.send(DbCommand::LoadStructure { schema: "shop".into(), table: "events".into() });
    let DbEvent::Structure { result: Ok(st_events), .. } = next_event(&mut rx).await else {
        panic!("expected Structure for events");
    };
    assert!(st_events.indexes.iter().any(|i| i.name == "ttl_events_expire_at" && i.method == "ttl"));
    assert!(st_events.indexes.iter().any(|i| {
        i.name == "ix_events_kind_created" && i.options.iter().any(|o| o == "DESC")
    }));
    assert!(st_events.estimated_rows.is_some_and(|n| n >= 5000));

    // LoadStructure on view active_customers.
    session.send(DbCommand::LoadStructure { schema: "shop".into(), table: "active_customers".into() });
    let DbEvent::Structure { result: Ok(st_view), .. } = next_event(&mut rx).await else {
        panic!("expected Structure for active_customers view");
    };
    assert_eq!(st_view.kind, RelationKind::View);
    assert!(st_view.columns.iter().any(|c| c.name == "email"));

    // LoadStructure on nonexistent collection -> DbError::NotFound.
    session.send(DbCommand::LoadStructure { schema: "shop".into(), table: "zz_does_not_exist".into() });
    let DbEvent::Structure { result: Err(err), .. } = next_event(&mut rx).await else {
        panic!("expected Structure error");
    };
    assert_eq!(err, DbError::NotFound);

    session.close();
}

#[tokio::test]
async fn query_find_ejson_paging_and_extra_overflow() {
    let Some(url) = require_env("query_find_ejson_paging_and_extra_overflow", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let opts = ConnectOptions::new(50, SessionRole::Query, "test").dialer(optional_dialer());
    let (session, mut rx, _, _) = open_session(&cfg_for(&url), SessionRole::Query, opts)
        .await
        .expect("query connect");

    // 1. EJSON filter on customers by ObjectId.
    session.send(DbCommand::Execute {
        id: 1,
        statements: vec![
            r#"{"find": "customers", "filter": {"_id": {"$oid": "650000000000000000000001"}}}"#.into(),
        ],
        paging: PagingMode::Hold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let DbEvent::Page { id: 1, columns: Some(cols), rows, more, .. } = next_event(&mut rx).await else {
        panic!("expected Page 1");
    };
    assert!(!more);
    assert_eq!(rows.len(), 1);
    assert_eq!(cols[0].name, "_id");
    assert!(cols.iter().all(|c| c.json && c.kind == ValueKind::Json));
    assert_eq!(rows[0][0].as_deref(), Some(r#"{"$oid":"650000000000000000000001"}"#));

    // 2. PagingMode::Hold + FetchMore + ClosePortal on 5000-doc events collection.
    session.send(DbCommand::Execute {
        id: 2,
        statements: vec![r#"{"find": "events", "sort": {"_id": 1}}"#.into()],
        paging: PagingMode::Hold,
        tx: TxRule::Auto,
        max_rows: Some(75),
    });
    let DbEvent::Page { id: 2, columns: Some(_), rows: p1, more: m1, .. } = next_event(&mut rx).await else {
        panic!("expected Page 1 for events");
    };
    assert_eq!(p1.len(), 50);
    assert!(m1);

    session.send(DbCommand::FetchMore { id: 2 });
    let DbEvent::Page { id: 2, columns: None, rows: p2, more: m2, .. } = next_event(&mut rx).await else {
        panic!("expected Page 2 for events");
    };
    assert_eq!(p2.len(), 25, "max_rows=75 must cap second page at 25 rows");
    assert!(!m2, "more must be false once max_rows reached");

    // 3. PagingMode::NoHold releases cursor immediately before Page.
    session.send(DbCommand::Execute {
        id: 3,
        statements: vec![r#"{"find": "events"}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    assert!(matches!(next_event(&mut rx).await, DbEvent::Released { id: 3 }));
    let DbEvent::Page { id: 3, rows: p3, more: m3, .. } = next_event(&mut rx).await else {
        panic!("expected Page after Released");
    };
    assert_eq!(p3.len(), 50);
    assert!(m3);

    // 4. TxRule::Manual is refused with NotSupported.
    session.send(DbCommand::Execute {
        id: 4,
        statements: vec![r#"{"find": "customers", "limit": 1}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Manual { steps: vec![], idle_timeout: None },
        max_rows: None,
    });
    assert!(matches!(
        next_event(&mut rx).await,
        DbEvent::Failed { id: 4, error: DbError::NotSupported, cancelled: false }
    ));

    // 5. Heterogeneous schema with page_size=2 routes unseen keys on page 2 into _extra.
    session.close();
    let opts2 = ConnectOptions::new(2, SessionRole::Query, "test").dialer(optional_dialer());
    let (session2, mut rx2, _, _) = open_session(&cfg_for(&url), SessionRole::Query, opts2)
        .await
        .expect("query connect 2");
    session2.send(DbCommand::Execute {
        id: 5,
        statements: vec![r#"{"find": "heterogeneous", "sort": {"_id": 1}}"#.into()],
        paging: PagingMode::Hold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let DbEvent::Page { id: 5, columns: Some(hcols), rows: hp1, more: hm1, .. } = next_event(&mut rx2).await else {
        panic!("expected heterogeneous page 1");
    };
    assert_eq!(hp1.len(), 2);
    assert!(hm1);
    assert_eq!(hcols.last().unwrap().name, "_extra");

    session2.send(DbCommand::FetchMore { id: 5 });
    let DbEvent::Page { id: 5, columns: None, rows: hp2, .. } = next_event(&mut rx2).await else {
        panic!("expected heterogeneous page 2");
    };
    assert_eq!(hp2.len(), 2);
    let extra_doc3 = hp2[0].last().unwrap().as_deref().expect("_extra populated on doc 3");
    assert!(extra_doc3.contains("invoice"), "expected invoice in _extra: {extra_doc3}");

    session2.send(DbCommand::ClosePortal { id: 5 });
    session2.close();
}

#[tokio::test]
async fn query_count_documents_distinct_aggregate_and_write() {
    let Some(url) = require_env("query_count_documents_distinct_aggregate_and_write", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let opts = ConnectOptions::new(50, SessionRole::Query, "test").dialer(optional_dialer());
    let (session, mut rx, _, _) = open_session(&cfg_for(&url), SessionRole::Query, opts)
        .await
        .expect("query connect");

    // countDocuments (total and filtered)
    session.send(DbCommand::Execute {
        id: 10,
        statements: vec![r#"{"countDocuments": "customers", "filter": {"tier": "silver"}}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let DbEvent::Page { id: 10, columns: Some(cols), rows, more: false, .. } = next_event(&mut rx).await else {
        panic!("expected countDocuments Page");
    };
    assert_eq!(cols[0].name, "n");
    assert_eq!(rows[0][0].as_deref(), Some(r#"{"$numberLong":"2"}"#));

    // distinct
    session.send(DbCommand::Execute {
        id: 11,
        statements: vec![r#"{"distinct": "customers", "key": "tier"}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let DbEvent::Page { id: 11, columns: Some(dcols), rows: drows, more: false, .. } = next_event(&mut rx).await else {
        panic!("expected distinct Page");
    };
    assert_eq!(dcols[0].name, "value");
    assert_eq!(drows.len(), 4);

    // pure-read aggregate
    session.send(DbCommand::Execute {
        id: 12,
        statements: vec![
            r#"{"aggregate": "customers", "pipeline": [{"$group": {"_id": "$tier", "cnt": {"$sum": 1}}}, {"$sort": {"_id": 1}}]}"#.into(),
        ],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let DbEvent::Page { id: 12, rows: arows, more: false, .. } = next_event(&mut rx).await else {
        panic!("expected aggregate Page");
    };
    assert_eq!(arows.len(), 4);

    // Write + cleanup on zz_ collection on writable session.
    let coll = format!("zz_test_write_{}", std::process::id());
    session.send(DbCommand::Execute {
        id: 13,
        statements: vec![format!(r#"{{"insert": "{coll}", "documents": [{{"_id": 1, "v": "ok"}}]}}"#)],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    assert!(matches!(next_event(&mut rx).await, DbEvent::Done { id: 13, outcome: Outcome::Affected(1), .. }));

    session.send(DbCommand::Execute {
        id: 14,
        statements: vec![format!(r#"{{"drop": "{coll}"}}"#)],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let _ = next_event(&mut rx).await;
    session.close();
}

#[tokio::test]
async fn read_only_proof_and_command_enforcement() {
    let Some(rw_url) = require_env("read_only_proof_and_command_enforcement", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let Some(ro_url) = require_env("read_only_proof_and_command_enforcement", "DATARIG_TEST_MONGO_RO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };

    // readWrite account (`datarig`) must be REFUSED when read_only = true.
    let rw_opts = ConnectOptions::new(50, SessionRole::Query, "test").read_only(true).dialer(optional_dialer());
    let (err, auth) = open_session(&cfg_for(&rw_url), SessionRole::Query, rw_opts)
        .await
        .err()
        .expect("readWrite user must be refused on read_only session");
    assert!(!auth);
    assert!(matches!(err, DbError::ReadOnlyWrites { .. }), "got: {err:?}");

    // read-only account (`datarig_ro`) must SUCCEED when read_only = true.
    let ro_opts = ConnectOptions::new(50, SessionRole::Query, "test").read_only(true).dialer(optional_dialer());
    let (session, mut rx, _, _) = open_session(&cfg_for(&ro_url), SessionRole::Query, ro_opts)
        .await
        .expect("datarig_ro must open read-only session");

    // Pure reads succeed.
    session.send(DbCommand::Execute {
        id: 20,
        statements: vec![r#"{"find": "customers", "limit": 2}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    assert!(matches!(next_event(&mut rx).await, DbEvent::Page { id: 20, .. }));

    // Writes, $out, $merge, and $where are refused BEFORE sending on the wire.
    for (id, stmt) in [
        (21, r#"{"insert": "customers", "documents": [{"x": 1}]}"#),
        (22, r#"{"aggregate": "customers", "pipeline": [{"$out": "zz_evil"}]}"#),
        (23, r#"{"aggregate": "customers", "pipeline": [{"$merge": {"into": "zz_evil"}}]}"#),
        (24, r#"{"find": "customers", "filter": {"$where": "true"}}"#),
    ] {
        session.send(DbCommand::Execute {
            id,
            statements: vec![stmt.into()],
            paging: PagingMode::NoHold,
            tx: TxRule::Auto,
            max_rows: None,
        });
        let ev = next_event(&mut rx).await;
        assert!(
            matches!(ev, DbEvent::Failed { id: eid, error: DbError::ReadWriteRefused, cancelled: false } if eid == id),
            "expected ReadWriteRefused for {stmt}, got {ev:?}"
        );
    }

    session.close();

    // Verify Meta session with datarig_ro lists `shop` cleanly.
    let ro_meta_opts = ConnectOptions::new(50, SessionRole::Meta, "test").read_only(true).dialer(optional_dialer());
    let (meta_sess, mut meta_rx, _, _) = open_session(&cfg_for(&ro_url), SessionRole::Meta, ro_meta_opts)
        .await
        .expect("datarig_ro meta session");
    let DbEvent::Schemas(Ok(ro_schemas)) = next_event(&mut meta_rx).await else {
        panic!("expected RO Schemas");
    };
    assert!(ro_schemas.contains(&"shop".to_string()), "ro schemas: {ro_schemas:?}");
    meta_sess.close();
}

#[tokio::test]
async fn cancel_via_max_time_ms_and_pre_start_cancel() {
    let Some(url) = require_env("cancel_via_max_time_ms_and_pre_start_cancel", "DATARIG_TEST_MONGO_URL", "DATARIG_REQUIRE_MONGO") else {
        return;
    };
    let opts = ConnectOptions::new(50, SessionRole::Query, "test").dialer(optional_dialer());
    let (session, mut rx, _, _) = open_session(&cfg_for(&url), SessionRole::Query, opts)
        .await
        .expect("query connect");

    // maxTimeMS=1 on a heavy $where sleep reliably triggers MongoDB error code 50 (MaxTimeMSExpired).
    session.send(DbCommand::Execute {
        id: 30,
        statements: vec![
            r#"{"find": "customers", "filter": {"$where": "sleep(500); return true;"}, "maxTimeMS": 10}"#.into(),
        ],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    let ev = next_event(&mut rx).await;
    assert!(
        matches!(ev, DbEvent::Failed { id: 30, error: DbError::Cancelled, cancelled: true }),
        "expected Cancelled from maxTimeMS, got {ev:?}"
    );

    // Session must remain usable after timeout cancellation.
    session.send(DbCommand::Execute {
        id: 31,
        statements: vec![r#"{"countDocuments": "customers"}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    assert!(matches!(next_event(&mut rx).await, DbEvent::Page { id: 31, .. }));

    // In-flight cancel on a long sleep using admin URL in the `shop` database via SessionContext.
    if let Some(admin_url) = var("DATARIG_TEST_MONGO_ADMIN_URL") {
        let a_opts = ConnectOptions::new(50, SessionRole::Query, "test")
            .context(datarig_core::driver::SessionContext { database: Some("shop".into()), schema: None })
            .dialer(optional_dialer());
        let (asess, mut arx, _, _) = open_session(&cfg_for(&admin_url), SessionRole::Query, a_opts)
            .await
            .expect("admin query connect");
        assert!(matches!(
            next_event(&mut arx).await,
            DbEvent::Context { ref database, .. } if database == "shop"
        ));
        asess.send(DbCommand::Execute {
            id: 32,
            statements: vec![r#"{"find": "customers", "filter": {"$where": "sleep(5000); return true;"}}"#.into()],
            paging: PagingMode::NoHold,
            tx: TxRule::Auto,
            max_rows: None,
        });
        tokio::time::sleep(Duration::from_millis(250)).await;
        asess.cancel();
        let ev = next_event(&mut arx).await;
        assert!(
            matches!(ev, DbEvent::Failed { id: 32, error: DbError::Cancelled, cancelled: true }),
            "expected Cancelled from killOp, got {ev:?}"
        );
        asess.close();
    }

    session.close();
}

#[tokio::test]
async fn tls_modes_and_certificate_rejection() {
    let Some(tls_url) = require_env("tls_modes_and_certificate_rejection", "DATARIG_TEST_MONGO_TLS_URL", "DATARIG_REQUIRE_TLS") else {
        return;
    };
    let Some(certs_dir) = require_env("tls_modes_and_certificate_rejection", "DATARIG_TEST_TLS_CERTS", "DATARIG_REQUIRE_TLS") else {
        return;
    };
    let dir = PathBuf::from(certs_dir);
    let ca = dir.join("ca.crt").to_string_lossy().into_owned();
    let other_ca = dir.join("other-ca.crt").to_string_lossy().into_owned();

    // 1. verify-full with matching CA & SAN (localhost) -> Verified::Full
    let mut cfg_full = cfg_for(&tls_url);
    cfg_full.sslmode = "verify-full".into();
    cfg_full.sslrootcert = Some(ca.clone());
    let info = MongoDriver
        .ping(&cfg_full, Duration::from_secs(10), optional_dialer())
        .await
        .expect("verify-full with ca.crt must succeed");
    assert!(matches!(info.encryption, Encryption::Tls { verified: Verified::Full, .. }), "{:?}", info.encryption);

    // 2. verify-full with wrong CA -> Untrusted
    let mut cfg_bad_ca = cfg_for(&tls_url);
    cfg_bad_ca.sslmode = "verify-full".into();
    cfg_bad_ca.sslrootcert = Some(other_ca);
    let err = MongoDriver
        .ping(&cfg_bad_ca, Duration::from_secs(10), optional_dialer())
        .await
        .expect_err("wrong CA must fail");
    assert!(matches!(err, PingError::Failed(DbError::Tls(TlsProblem::Untrusted))), "got: {err:?}");

    // 3. verify-full against 127.0.0.1 (not in cert SAN) -> NameMismatch
    let ip_url = tls_url.replace("@localhost:", "@127.0.0.1:");
    let mut cfg_mismatch = cfg_for(&ip_url);
    cfg_mismatch.sslmode = "verify-full".into();
    cfg_mismatch.sslrootcert = Some(ca.clone());
    let err = MongoDriver
        .ping(&cfg_mismatch, Duration::from_secs(10), optional_dialer())
        .await
        .expect_err("hostname mismatch must fail");
    assert!(
        matches!(err, PingError::Failed(DbError::Tls(TlsProblem::NameMismatch { .. }))),
        "got: {err:?}"
    );

    // 4. verify-ca against 127.0.0.1 with valid CA -> Verified::Chain
    let mut cfg_ca = cfg_for(&ip_url);
    cfg_ca.sslmode = "verify-ca".into();
    cfg_ca.sslrootcert = Some(ca);
    let info_ca = MongoDriver
        .ping(&cfg_ca, Duration::from_secs(10), optional_dialer())
        .await
        .expect("verify-ca must succeed");
    assert!(matches!(info_ca.encryption, Encryption::Tls { verified: Verified::Chain, .. }));

    // 5. require (unverified TLS) -> Verified::No
    let mut cfg_req = cfg_for(&ip_url);
    cfg_req.sslmode = "require".into();
    let info_req = MongoDriver
        .ping(&cfg_req, Duration::from_secs(10), optional_dialer())
        .await
        .expect("require must succeed");
    assert!(matches!(info_req.encryption, Encryption::Tls { verified: Verified::No, .. }));
}

#[tokio::test]
async fn replica_set_direct_connection_and_unauthenticated_ro_refused() {
    let Some(rs_url) = require_env(
        "replica_set_direct_connection_and_unauthenticated_ro_refused",
        "DATARIG_TEST_MONGO_RS_URL",
        "DATARIG_REQUIRE_MONGO",
    ) else {
        return;
    };

    let cfg = cfg_for(&rs_url);
    let info = MongoDriver
        .ping(&cfg, Duration::from_secs(10), optional_dialer())
        .await
        .expect("RS directConnection ping must succeed");
    assert_eq!(info.identity.engine, Fact::Known(EngineId::MongoDb));

    // Unauthenticated RS connection cannot be proven read-only.
    let ro_opts = ConnectOptions::new(50, SessionRole::Query, "test").read_only(true).dialer(optional_dialer());
    let (err, _) = open_session(&cfg, SessionRole::Query, ro_opts)
        .await
        .err()
        .expect("unauthenticated RS must be refused on read_only");
    assert!(matches!(err, DbError::ReadOnlyUnchecked(_)), "got: {err:?}");

    // Writable query works cleanly.
    let opts = ConnectOptions::new(50, SessionRole::Query, "test").dialer(optional_dialer());
    let (session, mut rx, _, _) = open_session(&cfg, SessionRole::Query, opts).await.expect("RS query connect");
    session.send(DbCommand::Execute {
        id: 40,
        statements: vec![r#"{"countDocuments": "customers"}"#.into()],
        paging: PagingMode::NoHold,
        tx: TxRule::Auto,
        max_rows: None,
    });
    assert!(matches!(next_event(&mut rx).await, DbEvent::Page { id: 40, .. }));
    session.close();
}

#[tokio::test]
async fn atlas_srv_live_connection() {
    let Some(atlas_url) = var("DATARIG_TEST_MONGO_ATLAS_URL") else {
        let _ = writeln!(std::io::stderr(), "SKIPPED atlas_srv_live_connection: DATARIG_TEST_MONGO_ATLAS_URL is unset");
        return;
    };
    let cfg = cfg_for(&atlas_url);
    let info = MongoDriver.ping(&cfg, Duration::from_secs(20), None).await.expect("Atlas ping");
    assert_eq!(info.identity.engine, Fact::Known(EngineId::MongoDb));
    assert!(matches!(info.encryption, Encryption::Tls { verified: Verified::Full, .. }));
}
