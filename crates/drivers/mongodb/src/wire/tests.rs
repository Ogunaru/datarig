use super::*;
use bson::doc;

#[test]
fn round_trips_op_msg_preserving_command_order() {
    let cmd = doc! { "find": "customers", "filter": { "tier": "gold" }, "limit": 5 };
    let limits = WireLimits::default();
    let frame = encode_op_msg(42, "shop", &cmd, limits).expect("encode");

    // Patch responseTo to 42 as a server reply would.
    let mut reply_frame = frame.clone();
    reply_frame[8..12].copy_from_slice(&42i32.to_le_bytes());

    let decoded = decode_op_msg(&reply_frame, 42, limits).expect("decode");
    let keys: Vec<&str> = decoded.body.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["find", "filter", "limit", "$db"]);
    assert_eq!(decoded.body.get_str("$db").unwrap(), "shop");
    assert!(decoded.sequences.is_empty());
}

#[test]
fn rejects_truncated_frame() {
    let err = decode_op_msg(&[0u8; 10], 1, WireLimits::default()).expect_err("truncated");
    assert!(matches!(err, DbError::Connection(_)));
}

#[test]
fn rejects_wrong_opcode() {
    let mut frame = encode_op_msg(7, "admin", &doc! { "ping": 1 }, WireLimits::default()).unwrap();
    frame[8..12].copy_from_slice(&7i32.to_le_bytes());
    frame[12..16].copy_from_slice(&1i32.to_le_bytes()); // OP_REPLY instead of OP_MSG
    let err = decode_op_msg(&frame, 7, WireLimits::default()).expect_err("bad opcode");
    assert!(matches!(err, DbError::Connection(_)));
}

#[test]
fn rejects_checksum_flag() {
    let mut frame = encode_op_msg(9, "admin", &doc! { "ping": 1 }, WireLimits::default()).unwrap();
    frame[8..12].copy_from_slice(&9i32.to_le_bytes());
    frame[16..20].copy_from_slice(&FLAG_CHECKSUM_PRESENT.to_le_bytes());
    let err = decode_op_msg(&frame, 9, WireLimits::default()).expect_err("checksum flag");
    assert!(matches!(err, DbError::Connection(_)));
}

#[test]
fn enforces_max_message_and_bson_size() {
    let tiny = WireLimits { max_message_size: 32, max_bson_size: 16 };
    let cmd = doc! { "find": "a_collection_name_that_exceeds_sixteen_bytes" };
    let err = encode_op_msg(1, "shop", &cmd, tiny).expect_err("oversized bson");
    assert!(matches!(err, DbError::Connection(_)));

    let big_frame = encode_op_msg(1, "shop", &cmd, WireLimits::default()).unwrap();
    let mut reply = big_frame;
    reply[8..12].copy_from_slice(&1i32.to_le_bytes());
    let err = decode_op_msg(&reply, 1, tiny).expect_err("oversized reply");
    assert!(matches!(err, DbError::Connection(_)));
}

#[test]
fn decodes_multi_section_reply_with_kind_1_sequence() {
    let body = doc! { "ok": 1.0 };
    let mut body_bytes = Vec::new();
    body.to_writer(&mut body_bytes).unwrap();

    let d1 = doc! { "_id": 1 };
    let d2 = doc! { "_id": 2 };
    let mut seq_payload = Vec::new();
    seq_payload.extend_from_slice(b"documents\0");
    d1.to_writer(&mut seq_payload).unwrap();
    d2.to_writer(&mut seq_payload).unwrap();
    let seq_size = (4 + seq_payload.len()) as i32;

    let total_len = (MIN_OP_MSG_LEN + 1 + body_bytes.len() + 1 + 4 + seq_payload.len()) as i32;
    let mut frame = Vec::new();
    frame.extend_from_slice(&total_len.to_le_bytes());
    frame.extend_from_slice(&100i32.to_le_bytes());
    frame.extend_from_slice(&55i32.to_le_bytes());
    frame.extend_from_slice(&OP_MSG.to_le_bytes());
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame.push(0u8);
    frame.extend_from_slice(&body_bytes);
    frame.push(1u8);
    frame.extend_from_slice(&seq_size.to_le_bytes());
    frame.extend_from_slice(&seq_payload);

    let reply = decode_op_msg(&frame, 55, WireLimits::default()).expect("multi-section decode");
    assert!(check_ok(&reply.body).is_ok());
    assert_eq!(reply.sequences.len(), 1);
    assert_eq!(reply.sequences[0].0, "documents");
    assert_eq!(reply.sequences[0].1, vec![d1, d2]);
}

#[tokio::test]
async fn duplex_stream_command_round_trip() {
    let (mut client, mut server) = tokio::io::duplex(4096);
    let limits = WireLimits::default();

    let server_task = tokio::spawn(async move {
        let req_frame = read_frame(&mut server, limits).await.ok().expect("read request");
        let req_id = i32::from_le_bytes([req_frame[4], req_frame[5], req_frame[6], req_frame[7]]);
        let mut resp_bytes = Vec::new();
        doc! { "ok": 1.0, "echo": "pong" }.to_writer(&mut resp_bytes).unwrap();
        let total = (MIN_OP_MSG_LEN + 1 + resp_bytes.len()) as i32;
        let mut resp = Vec::new();
        resp.extend_from_slice(&total.to_le_bytes());
        resp.extend_from_slice(&99i32.to_le_bytes());
        resp.extend_from_slice(&req_id.to_le_bytes());
        resp.extend_from_slice(&OP_MSG.to_le_bytes());
        resp.extend_from_slice(&0u32.to_le_bytes());
        resp.push(0u8);
        resp.extend_from_slice(&resp_bytes);
        write_frame(&mut server, &resp).await.expect("write response");
    });

    let reply = run_command_raw(&mut client, 12, "admin", &doc! { "ping": 1 }, limits, |e| {
        DbError::Connection(Fault::io(e))
    })
    .await
    .expect("run_command");
    assert_eq!(reply.body.get_str("echo").unwrap(), "pong");
    server_task.await.unwrap();
}
