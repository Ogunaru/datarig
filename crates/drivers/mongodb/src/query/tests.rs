use super::*;
use crate::wire::{OP_MSG, WireLimits, decode_op_msg, read_frame, write_frame};
use tokio::io::{AsyncRead, AsyncWrite};

#[test]
fn translates_count_documents_into_aggregate_pipeline() {
    let parsed = parse_command(
        r#"{
            "countDocuments": "customers",
            "filter": {"tier": "gold"},
            "skip": 2,
            "limit": 10,
            "hint": "ux_customers_email",
            "maxTimeMS": 2500
        }"#,
    )
    .expect("parse");

    let prepared = prepare_command(&parsed, 100, None, "tag-1", None).expect("prepare");
    assert_eq!(prepared.kind, PreparedKind::CountDocuments);
    let keys: Vec<&str> = prepared.doc.keys().map(String::as_str).collect();
    assert_eq!(keys[0], "aggregate");
    assert_eq!(prepared.doc.get_str("aggregate").unwrap(), "customers");
    assert_eq!(prepared.doc.get_str("hint").unwrap(), "ux_customers_email");
    assert_eq!(prepared.doc.get_i32("maxTimeMS").unwrap(), 2500);
    assert_eq!(prepared.doc.get_str("comment").unwrap(), "tag-1");

    let pipeline = prepared.doc.get_array("pipeline").unwrap();
    assert_eq!(pipeline.len(), 4);
    assert!(pipeline[0].as_document().unwrap().contains_key("$match"));
    assert_eq!(pipeline[1].as_document().unwrap().get_i64("$skip").unwrap(), 2);
    assert_eq!(pipeline[2].as_document().unwrap().get_i64("$limit").unwrap(), 10);
    assert!(pipeline[3].as_document().unwrap().contains_key("$group"));
}

#[test]
fn translates_count_documents_without_optional_fields() {
    let parsed = parse_command(r#"{"countDocuments": "events"}"#).expect("parse");
    let prepared = prepare_command(&parsed, 100, None, "tag-2", Some(5000)).expect("prepare");
    let pipeline = prepared.doc.get_array("pipeline").unwrap();
    assert_eq!(pipeline.len(), 2);
    assert_eq!(pipeline[0].as_document().unwrap().get_document("$match").unwrap(), &Document::new());
    assert_eq!(prepared.doc.get_i64("maxTimeMS").unwrap(), 5000);
}

#[test]
fn translates_count_documents_with_query_alias_and_rejects_both() {
    let parsed = parse_command(r#"{"countDocuments": "orders", "query": {"open": true}}"#).expect("parse");
    let prepared = prepare_command(&parsed, 100, None, "tag-q", None).expect("prepare");
    let pipeline = prepared.doc.get_array("pipeline").unwrap();
    let match_doc = pipeline[0].as_document().unwrap().get_document("$match").unwrap();
    assert!(match_doc.get_bool("open").unwrap());

    let both = parse_command(r#"{"countDocuments": "orders", "filter": {}, "query": {}}"#).expect("parse");
    let err = prepare_command(&both, 100, None, "tag-b", None).expect_err("both filter and query must fail");
    assert!(matches!(err, DbError::Settings(_)));
}

#[test]
fn find_injects_batch_size_and_respects_max_rows() {
    let parsed = parse_command(r#"{"find": "events", "filter": {"ok": true}}"#).expect("parse");
    let prepared = prepare_command(&parsed, 50, Some(20), "tag-3", None).expect("prepare");
    assert_eq!(prepared.doc.get_i64("limit").unwrap(), 20);
    assert_eq!(prepared.doc.get_i32("batchSize").unwrap(), 20);
    assert_eq!(prepared.effective_max_rows, Some(20));

    let uncapped = prepare_command(&parsed, 50, None, "tag-4", None).expect("prepare");
    assert!(!uncapped.doc.contains_key("limit"));
    assert_eq!(uncapped.doc.get_i32("batchSize").unwrap(), 51);
}

#[test]
fn aggregate_injects_cursor_document_if_missing() {
    let parsed = parse_command(r#"{"aggregate": "events", "pipeline": [{"$limit": 5}]}"#).expect("parse");
    let prepared = prepare_command(&parsed, 100, None, "tag-5", None).expect("prepare");
    let cursor = prepared.doc.get_document("cursor").expect("cursor injected");
    assert_eq!(cursor.get_i32("batchSize").unwrap(), 101);
}

#[test]
fn reply_drop_guard_emits_no_result_when_unanswered() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    {
        let _guard = Reply::new(77, &tx);
    }
    match rx.try_recv().expect("event") {
        DbEvent::Failed { id: 77, error: DbError::NoResult, cancelled: false } => {}
        other => panic!("unexpected event: {other:?}"),
    }
}

async fn mock_reply<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, reply_doc: Document) -> Document {
    let limits = WireLimits::default();
    let req_frame = read_frame(stream, limits).await.ok().expect("read request");
    let req_id = i32::from_le_bytes([req_frame[4], req_frame[5], req_frame[6], req_frame[7]]);
    // Decode client request (responseTo is 0 on client requests).
    let req_body = decode_op_msg(&req_frame, 0, limits).expect("decode request").body;

    let mut body_bytes = Vec::new();
    reply_doc.to_writer(&mut body_bytes).expect("encode reply");
    let total = (20 + 1 + body_bytes.len()) as i32;
    let mut frame = Vec::with_capacity(total as usize);
    frame.extend_from_slice(&total.to_le_bytes());
    frame.extend_from_slice(&1i32.to_le_bytes());
    frame.extend_from_slice(&req_id.to_le_bytes());
    frame.extend_from_slice(&OP_MSG.to_le_bytes());
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame.push(0u8);
    frame.extend_from_slice(&body_bytes);
    write_frame(stream, &frame).await.expect("write reply");
    req_body
}

#[tokio::test]
async fn max_rows_page_size_plus_one_preserves_buffered_row_and_kills_cursor() {
    let (client, mut server) = tokio::io::duplex(16 * 1024);
    let mut conn = MongoConn::from_stream(Box::new(client));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let canceller = MongoCanceller::new();
    let mut held: Option<HeldCursor> = None;

    // Server returns page_size + 1 (3) docs with non-zero cursor_id=99, then expects killCursors.
    let server_task = tokio::spawn(async move {
        let req1 = mock_reply(
            &mut server,
            doc! {
                "ok": 1.0,
                "cursor": {
                    "id": 99i64,
                    "ns": "shop.events",
                    "firstBatch": [
                        { "_id": 1i32 },
                        { "_id": 2i32 },
                        { "_id": 3i32 },
                    ]
                }
            },
        )
        .await;
        assert_eq!(req1.get_str("find").unwrap(), "events");
        assert_eq!(req1.get_i32("batchSize").unwrap(), 3);

        // Because max_rows=3 was already satisfied by firstBatch, driver must immediately kill cursor 99.
        let req2 = mock_reply(&mut server, doc! { "ok": 1.0, "cursorsKilled": [99i64] }).await;
        assert_eq!(req2.get_str("killCursors").unwrap(), "events");
    });

    let mut ctx = ExecCtx {
        conn: &mut conn,
        db: "shop",
        events: &tx,
        canceller: &canceller,
        page_size: 2,
        read_only: false,
        default_max_time_ms: None,
        held: &mut held,
    };

    execute(
        &mut ctx,
        10,
        vec![r#"{"find": "events"}"#.into()],
        PagingMode::Hold,
        TxRule::Auto,
        Some(3), // page_size (2) + 1
    )
    .await
    .expect("execute ok");

    match rx.try_recv().expect("page 1") {
        DbEvent::Page { id: 10, columns: Some(_), rows, more: true, .. } => {
            assert_eq!(rows.len(), 2, "first page has page_size rows");
            assert_eq!(rows[0][0].as_deref(), Some(r#"{"$numberInt":"1"}"#));
            assert_eq!(rows[1][0].as_deref(), Some(r#"{"$numberInt":"2"}"#));
        }
        other => panic!("unexpected page 1 event: {other:?}"),
    }

    // FetchMore must drain the 3rd buffered row without dropping it or calling getMore.
    fetch_more(&mut ctx, 10).await.expect("fetch_more ok");
    match rx.try_recv().expect("page 2") {
        DbEvent::Page { id: 10, columns: None, rows, more: false, .. } => {
            assert_eq!(rows.len(), 1, "buffered 3rd row must not be dropped");
            assert_eq!(rows[0][0].as_deref(), Some(r#"{"$numberInt":"3"}"#));
        }
        other => panic!("unexpected page 2 event: {other:?}"),
    }
    assert!(held.is_none());
    server_task.await.unwrap();
}

#[tokio::test]
async fn intermediate_get_more_server_error_does_not_kill_session() {
    let (client, mut server) = tokio::io::duplex(16 * 1024);
    let mut conn = MongoConn::from_stream(Box::new(client));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let canceller = MongoCanceller::new();
    let mut held: Option<HeldCursor> = None;

    let server_task = tokio::spawn(async move {
        // Statement 0: find returns cursor_id = 42.
        let _ = mock_reply(
            &mut server,
            doc! {
                "ok": 1.0,
                "cursor": {
                    "id": 42i64,
                    "ns": "shop.events",
                    "firstBatch": [{ "_id": 1i32 }]
                }
            },
        )
        .await;
        // getMore fails with server error (CursorNotFound = 43).
        let req2 = mock_reply(
            &mut server,
            doc! { "ok": 0.0, "code": 43i32, "codeName": "CursorNotFound", "errmsg": "cursor not found" },
        )
        .await;
        assert_eq!(req2.get_i64("getMore").unwrap(), 42);
        // Best-effort killCursors on non-transport error.
        let req3 = mock_reply(&mut server, doc! { "ok": 1.0 }).await;
        assert_eq!(req3.get_str("killCursors").unwrap(), "events");
    });

    let mut ctx = ExecCtx {
        conn: &mut conn,
        db: "shop",
        events: &tx,
        canceller: &canceller,
        page_size: 2,
        read_only: false,
        default_max_time_ms: None,
        held: &mut held,
    };

    // Must return Ok(()) (session stays alive) and emit DbEvent::Failed for the run.
    let res = execute(
        &mut ctx,
        20,
        vec![r#"{"find": "events"}"#.into(), r#"{"countDocuments": "events"}"#.into()],
        PagingMode::NoHold,
        TxRule::Auto,
        None,
    )
    .await;
    assert!(res.is_ok(), "server error during intermediate getMore must not terminate session: {res:?}");

    let mut saw_failed = false;
    while let Ok(ev) = rx.try_recv() {
        if let DbEvent::Failed { id: 20, error: DbError::Server(msg), cancelled: false } = ev {
            assert!(msg.text.contains("CursorNotFound"));
            saw_failed = true;
        }
    }
    assert!(saw_failed, "expected Failed event for intermediate getMore server error");
    server_task.await.unwrap();
}
