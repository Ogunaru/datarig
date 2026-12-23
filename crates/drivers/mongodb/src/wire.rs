//! Pure-Rust MongoDB `OP_MSG` (opcode `2013`) wire protocol framing, size enforcement,
//! multi-section reply decoding, and command execution helpers.

use bson::{Bson, Document};
use datarig_core::driver::{DbError, ServerMessage};
use datarig_core::fault::Fault;
use std::io::Cursor;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// MongoDB `OP_MSG` opcode (MongoDB 3.6+, `maxWireVersion >= 6`).
pub(crate) const OP_MSG: i32 = 2013;

/// Minimum wire version supporting `OP_MSG` (MongoDB 3.6).
pub(crate) const MIN_WIRE_VERSION: i32 = 6;

/// Default maximum wire message size (48 MiB), updated from `hello.maxMessageSizeBytes`.
pub(crate) const DEFAULT_MAX_MESSAGE_SIZE: usize = 48 * 1024 * 1024;

/// Default maximum single BSON document size (16 MiB), updated from `hello.maxBsonObjectSize`.
pub(crate) const DEFAULT_MAX_BSON_OBJECT_SIZE: usize = 16 * 1024 * 1024;

/// Standard MongoDB message header length in bytes (`messageLength`, `requestID`, `responseTo`, `opCode`).
const HEADER_LEN: usize = 16;

/// Header + 4-byte `flagBits`.
const MIN_OP_MSG_LEN: usize = HEADER_LEN + 4;

/// `OP_MSG` flag bit 0: CRC-32C checksum follows the sections (unsupported; rejected if set).
pub(crate) const FLAG_CHECKSUM_PRESENT: u32 = 1 << 0;

/// `OP_MSG` flag bit 1: sender will send another message without waiting for a response.
const FLAG_MORE_TO_COME: u32 = 1 << 1;

/// Mask for required flag bits `0..=15` that this driver does not understand.
const UNKNOWN_REQUIRED_FLAGS_MASK: u32 = 0x0000_FFFF & !(FLAG_CHECKSUM_PRESENT | FLAG_MORE_TO_COME);

/// Wire framing limits enforced on both outbound requests and inbound replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WireLimits {
    pub(crate) max_message_size: usize,
    pub(crate) max_bson_size: usize,
}

impl Default for WireLimits {
    fn default() -> Self {
        Self {
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            max_bson_size: DEFAULT_MAX_BSON_OBJECT_SIZE,
        }
    }
}

/// Decoded `OP_MSG` reply: one Kind 0 body document plus any Kind 1 document sequences.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpMsgReply {
    pub(crate) body: Document,
    pub(crate) sequences: Vec<(String, Vec<Document>)>,
}

/// A command-level error returned inside an `OP_MSG` body (`ok != 1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MongoServerError {
    pub(crate) code: Option<i32>,
    pub(crate) code_name: Option<String>,
    pub(crate) message: String,
}

impl MongoServerError {
    /// MongoDB error code 13: Unauthorized.
    pub(crate) const UNAUTHORIZED: i32 = 13;
    /// MongoDB error code 18: AuthenticationFailed.
    pub(crate) const AUTHENTICATION_FAILED: i32 = 18;
    /// MongoDB error code 50: MaxTimeMSExpired.
    pub(crate) const MAX_TIME_MS_EXPIRED: i32 = 50;
    /// MongoDB error code 59: CommandNotFound.
    pub(crate) const COMMAND_NOT_FOUND: i32 = 59;
    /// MongoDB error code 11601: Interrupted.
    pub(crate) const INTERRUPTED: i32 = 11601;
    /// MongoDB Atlas Proxy error code 8000: AtlasError (used for bad auth on shared tiers).
    pub(crate) const ATLAS_ERROR: i32 = 8000;

    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(self.code, Some(Self::MAX_TIME_MS_EXPIRED | Self::INTERRUPTED))
    }

    pub(crate) fn is_auth_error(&self) -> bool {
        self.code == Some(Self::AUTHENTICATION_FAILED)
            || (self.code == Some(Self::ATLAS_ERROR) && self.message.to_ascii_lowercase().contains("bad auth"))
    }

    pub(crate) fn into_db_error(self) -> DbError {
        if self.is_cancelled() {
            return DbError::Cancelled;
        }
        if self.is_auth_error() {
            return DbError::AccessDenied(self.message);
        }
        let text = match (&self.code_name, self.code) {
            (Some(name), Some(code)) if !name.is_empty() => format!("{name} ({code}): {}", self.message),
            (_, Some(code)) => format!("MongoDB error {code}: {}", self.message),
            _ => self.message,
        };
        DbError::Server(ServerMessage::from(text))
    }
}

/// Inspect a MongoDB reply document's `ok` field and extract any command error.
pub(crate) fn check_ok(doc: &Document) -> Result<(), MongoServerError> {
    let ok = match doc.get("ok") {
        Some(Bson::Double(f)) => *f == 1.0,
        Some(Bson::Int32(n)) => *n == 1,
        Some(Bson::Int64(n)) => *n == 1,
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let code = doc.get_i32("code").ok().or_else(|| doc.get_i64("code").ok().and_then(|v| i32::try_from(v).ok()));
    let code_name = doc.get_str("codeName").ok().map(str::to_string);
    let message = doc
        .get_str("errmsg")
        .ok()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "command failed".to_string());
    Err(MongoServerError { code, code_name, message })
}

/// Encode a MongoDB command document into an `OP_MSG` wire frame, attaching `"$db": db` while
/// preserving exact key order (so the command name remains the first BSON key).
pub(crate) fn encode_op_msg(
    request_id: i32,
    db: &str,
    cmd: &Document,
    limits: WireLimits,
) -> Result<Vec<u8>, DbError> {
    let mut body = Document::new();
    for (k, v) in cmd {
        if k != "$db" {
            body.insert(k.clone(), v.clone());
        }
    }
    body.insert("$db", db);

    let mut doc_bytes = Vec::new();
    body.to_writer(&mut doc_bytes)
        .map_err(|e| DbError::Connection(Fault::other(format!("failed to encode BSON command: {e}"))))?;

    if doc_bytes.len() > limits.max_bson_size {
        return Err(DbError::Connection(Fault::other(format!(
            "BSON command size {} exceeds maxBsonObjectSize {}",
            doc_bytes.len(),
            limits.max_bson_size
        ))));
    }

    let total_len = MIN_OP_MSG_LEN + 1 + doc_bytes.len();
    if total_len > limits.max_message_size {
        return Err(DbError::Connection(Fault::other(format!(
            "OP_MSG frame size {total_len} exceeds maxMessageSizeBytes {}",
            limits.max_message_size
        ))));
    }
    let total_len_i32 = i32::try_from(total_len)
        .map_err(|_| DbError::Connection(Fault::other("OP_MSG frame length overflows i32")))?;

    let mut frame = Vec::with_capacity(total_len);
    frame.extend_from_slice(&total_len_i32.to_le_bytes());
    frame.extend_from_slice(&request_id.to_le_bytes());
    frame.extend_from_slice(&0i32.to_le_bytes()); // responseTo
    frame.extend_from_slice(&OP_MSG.to_le_bytes());
    frame.extend_from_slice(&0u32.to_le_bytes()); // flagBits
    frame.push(0u8); // Section Kind 0 (body)
    frame.extend_from_slice(&doc_bytes);
    Ok(frame)
}

/// Decode a complete `OP_MSG` reply frame, validating header fields, flag bits, and section
/// boundaries against `limits`.
pub(crate) fn decode_op_msg(
    frame: &[u8],
    expected_response_to: i32,
    limits: WireLimits,
) -> Result<OpMsgReply, DbError> {
    if frame.len() < MIN_OP_MSG_LEN {
        return Err(DbError::Connection(Fault::other(format!(
            "truncated OP_MSG frame: {} bytes (minimum {MIN_OP_MSG_LEN})",
            frame.len()
        ))));
    }
    if frame.len() > limits.max_message_size {
        return Err(DbError::Connection(Fault::other(format!(
            "OP_MSG reply size {} exceeds maxMessageSizeBytes {}",
            frame.len(),
            limits.max_message_size
        ))));
    }

    let msg_len = i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
    let _request_id = i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
    let response_to = i32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]);
    let op_code = i32::from_le_bytes([frame[12], frame[13], frame[14], frame[15]]);
    let flag_bits = u32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]);

    if usize::try_from(msg_len).ok() != Some(frame.len()) {
        return Err(DbError::Connection(Fault::other(format!(
            "OP_MSG messageLength {msg_len} does not match frame length {}",
            frame.len()
        ))));
    }
    if op_code != OP_MSG {
        return Err(DbError::Connection(Fault::other(format!(
            "unexpected MongoDB wire opcode {op_code} (expected OP_MSG {OP_MSG})"
        ))));
    }
    if response_to != expected_response_to {
        return Err(DbError::Connection(Fault::other(format!(
            "mismatched OP_MSG responseTo {response_to} (expected {expected_response_to})"
        ))));
    }
    if flag_bits & FLAG_CHECKSUM_PRESENT != 0 {
        return Err(DbError::Connection(Fault::other("OP_MSG checksumPresent flag is not supported")));
    }
    if flag_bits & UNKNOWN_REQUIRED_FLAGS_MASK != 0 {
        return Err(DbError::Connection(Fault::other(format!(
            "unsupported required OP_MSG flag bits: 0x{flag_bits:08x}"
        ))));
    }

    let mut pos = MIN_OP_MSG_LEN;
    let mut body: Option<Document> = None;
    let mut sequences: Vec<(String, Vec<Document>)> = Vec::new();

    while pos < frame.len() {
        let kind = frame[pos];
        pos += 1;
        match kind {
            0 => {
                if body.is_some() {
                    return Err(DbError::Connection(Fault::other("duplicate OP_MSG Kind 0 body section")));
                }
                let doc = read_bson_doc(frame, &mut pos, limits.max_bson_size)?;
                body = Some(doc);
            }
            1 => {
                if pos + 4 > frame.len() {
                    return Err(DbError::Connection(Fault::other("truncated OP_MSG Kind 1 section size")));
                }
                let seq_size = i32::from_le_bytes([frame[pos], frame[pos + 1], frame[pos + 2], frame[pos + 3]]);
                let seq_size = usize::try_from(seq_size)
                    .ok()
                    .filter(|&n| n >= 4)
                    .ok_or_else(|| DbError::Connection(Fault::other(format!("invalid OP_MSG Kind 1 size {seq_size}"))))?;
                let seq_end = pos
                    .checked_add(seq_size)
                    .filter(|&end| end <= frame.len())
                    .ok_or_else(|| DbError::Connection(Fault::other("truncated OP_MSG Kind 1 section")))?;
                pos += 4;

                let nul_rel = frame[pos..seq_end]
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| DbError::Connection(Fault::other("unterminated OP_MSG Kind 1 identifier")))?;
                let ident = std::str::from_utf8(&frame[pos..pos + nul_rel])
                    .map_err(|_| DbError::Connection(Fault::other("non-UTF-8 OP_MSG Kind 1 identifier")))?
                    .to_string();
                pos += nul_rel + 1;

                let mut docs = Vec::new();
                while pos < seq_end {
                    let doc = read_bson_doc(&frame[..seq_end], &mut pos, limits.max_bson_size)?;
                    docs.push(doc);
                }
                sequences.push((ident, docs));
            }
            other => {
                return Err(DbError::Connection(Fault::other(format!("unsupported OP_MSG section kind {other}"))));
            }
        }
    }

    let body = body.ok_or_else(|| DbError::Connection(Fault::other("OP_MSG reply missing Kind 0 body section")))?;
    Ok(OpMsgReply { body, sequences })
}

fn read_bson_doc(buf: &[u8], pos: &mut usize, max_bson_size: usize) -> Result<Document, DbError> {
    if *pos + 4 > buf.len() {
        return Err(DbError::Connection(Fault::other("truncated BSON document header")));
    }
    let doc_len = i32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    let doc_len = usize::try_from(doc_len)
        .ok()
        .filter(|&n| n >= 5)
        .ok_or_else(|| DbError::Connection(Fault::other(format!("invalid BSON document length {doc_len}"))))?;
    if doc_len > max_bson_size {
        return Err(DbError::Connection(Fault::other(format!(
            "BSON document length {doc_len} exceeds maxBsonObjectSize {max_bson_size}"
        ))));
    }
    let end = pos
        .checked_add(doc_len)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| DbError::Connection(Fault::other("truncated BSON document payload")))?;
    let mut cursor = Cursor::new(&buf[*pos..end]);
    let doc = Document::from_reader(&mut cursor)
        .map_err(|e| DbError::Connection(Fault::other(format!("invalid BSON document: {e}"))))?;
    if cursor.position() as usize != doc_len {
        return Err(DbError::Connection(Fault::other("BSON document length mismatch")));
    }
    *pos = end;
    Ok(doc)
}

/// Write a pre-encoded `OP_MSG` frame and flush `stream`.
pub(crate) async fn write_frame<S>(stream: &mut S, frame: &[u8]) -> Result<(), std::io::Error>
where
    S: AsyncWrite + Unpin,
{
    stream.write_all(frame).await?;
    stream.flush().await
}

/// Read one complete wire frame from `stream`, validating its declared length against
/// `limits.max_message_size` before allocating.
pub(crate) async fn read_frame<S>(stream: &mut S, limits: WireLimits) -> Result<Vec<u8>, ReadFrameError>
where
    S: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.map_err(ReadFrameError::Io)?;
    let msg_len = i32::from_le_bytes(len_buf);
    let total_len = usize::try_from(msg_len)
        .ok()
        .filter(|&n| n >= MIN_OP_MSG_LEN)
        .ok_or_else(|| {
            ReadFrameError::Protocol(DbError::Connection(Fault::other(format!(
                "invalid MongoDB wire messageLength {msg_len}"
            ))))
        })?;
    if total_len > limits.max_message_size {
        return Err(ReadFrameError::Protocol(DbError::Connection(Fault::other(format!(
            "MongoDB reply size {total_len} exceeds maxMessageSizeBytes {}",
            limits.max_message_size
        )))));
    }
    let mut frame = vec![0u8; total_len];
    frame[..4].copy_from_slice(&len_buf);
    stream.read_exact(&mut frame[4..]).await.map_err(ReadFrameError::Io)?;
    Ok(frame)
}

/// Error returned while reading an `OP_MSG` frame from a stream.
pub(crate) enum ReadFrameError {
    Io(std::io::Error),
    Protocol(DbError),
}

/// Execute a single MongoDB command over `stream` and return the decoded `OP_MSG` reply body.
pub(crate) async fn run_command_raw<S>(
    stream: &mut S,
    request_id: i32,
    db: &str,
    cmd: &Document,
    limits: WireLimits,
    map_io: impl Fn(&std::io::Error) -> DbError,
) -> Result<OpMsgReply, DbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = encode_op_msg(request_id, db, cmd, limits)?;
    write_frame(stream, &frame).await.map_err(|e| map_io(&e))?;
    let reply_frame = match read_frame(stream, limits).await {
        Ok(f) => f,
        Err(ReadFrameError::Io(e)) => return Err(map_io(&e)),
        Err(ReadFrameError::Protocol(e)) => return Err(e),
    };
    decode_op_msg(&reply_frame, request_id, limits)
}

#[cfg(test)]
mod tests;
