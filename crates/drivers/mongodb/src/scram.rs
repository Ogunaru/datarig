//! Pure-Rust `SCRAM-SHA-256` (RFC 5802 / RFC 7677) authentication over MongoDB `saslStart` /
//! `saslContinue`, using `ring`, `stringprep::saslprep`, `data_encoding`, and `zeroize`.

use crate::connect::MongoConn;
use bson::{Binary, Document, doc, spec::BinarySubtype};
use data_encoding::BASE64;
use datarig_core::driver::DbError;
use ring::digest::{SHA256, digest};
use ring::hmac::{HMAC_SHA256, Key, sign, verify};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use std::num::NonZeroU32;
use zeroize::Zeroize;

/// Minimum PBKDF2 iteration count accepted from the server (RFC 7677 / MongoDB spec).
pub(crate) const MIN_ITERATIONS: u32 = 4096;

/// Upper bound on PBKDF2 iterations to guard against DoS from a malicious server.
pub(crate) const MAX_ITERATIONS: u32 = 1_000_000;

/// Errors raised during `SCRAM-SHA-256` protocol execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScramError {
    NullByteInCredential,
    SaslPrep(String),
    RngFailed,
    MalformedServerMessage(String),
    NonceMismatch,
    InvalidIterations(u32),
    InvalidSalt,
    ServerError(String),
    InvalidServerSignature,
}

impl std::fmt::Display for ScramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NullByteInCredential => f.write_str("SCRAM username and password must not contain NUL bytes"),
            Self::SaslPrep(e) => write!(f, "SASLprep failed: {e}"),
            Self::RngFailed => f.write_str("system RNG failed while generating SCRAM nonce"),
            Self::MalformedServerMessage(m) => write!(f, "malformed SCRAM server message: {m}"),
            Self::NonceMismatch => f.write_str("SCRAM server nonce does not extend client nonce"),
            Self::InvalidIterations(i) => {
                write!(f, "SCRAM iteration count {i} outside [{MIN_ITERATIONS}, {MAX_ITERATIONS}]")
            }
            Self::InvalidSalt => f.write_str("SCRAM server salt is not valid base64"),
            Self::ServerError(e) => write!(f, "SCRAM server error: {e}"),
            Self::InvalidServerSignature => f.write_str("SCRAM server signature verification failed"),
        }
    }
}

/// Stateful `SCRAM-SHA-256` client exchange. Sensitive material is zeroized on drop.
pub(crate) struct ScramClient {
    client_nonce: String,
    client_first_bare: String,
    password_prep: String,
    server_key: Option<[u8; 32]>,
    auth_message: String,
}

impl Drop for ScramClient {
    fn drop(&mut self) {
        self.password_prep.zeroize();
        self.auth_message.zeroize();
        if let Some(key) = &mut self.server_key {
            key.zeroize();
        }
    }
}

impl ScramClient {
    /// Start a new `SCRAM-SHA-256` exchange with a freshly generated 24-byte random nonce.
    pub(crate) fn new(username: &str, password: &str) -> Result<(Self, String), ScramError> {
        let mut nonce_bytes = [0u8; 24];
        SystemRandom::new().fill(&mut nonce_bytes).map_err(|_| ScramError::RngFailed)?;
        let client_nonce = BASE64.encode(&nonce_bytes);
        Self::with_nonce(username, password, client_nonce)
    }

    /// Start a new `SCRAM-SHA-256` exchange with a caller-supplied client nonce (for RFC vectors).
    pub(crate) fn with_nonce(
        username: &str,
        password: &str,
        client_nonce: String,
    ) -> Result<(Self, String), ScramError> {
        if username.contains('\0') || password.contains('\0') {
            return Err(ScramError::NullByteInCredential);
        }
        let user_prep = stringprep::saslprep(username).map_err(|e| ScramError::SaslPrep(e.to_string()))?;
        let password_prep =
            stringprep::saslprep(password).map_err(|e| ScramError::SaslPrep(e.to_string()))?.into_owned();
        let escaped_user = escape_username(&user_prep);
        let client_first_bare = format!("n={escaped_user},r={client_nonce}");
        let client_first_msg = format!("n,,{client_first_bare}");
        Ok((
            Self {
                client_nonce,
                client_first_bare,
                password_prep,
                server_key: None,
                auth_message: String::new(),
            },
            client_first_msg,
        ))
    }

    /// Process the server-first message (`r=...,s=...,i=...`) and produce the client-final message.
    pub(crate) fn process_server_first(&mut self, server_first: &str) -> Result<String, ScramError> {
        let mut server_nonce: Option<&str> = None;
        let mut salt_b64: Option<&str> = None;
        let mut iterations: Option<u32> = None;

        for part in server_first.split(',') {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| ScramError::MalformedServerMessage("missing '=' in attribute".into()))?;
            match k {
                "r" => server_nonce = Some(v),
                "s" => salt_b64 = Some(v),
                "i" => {
                    let i = v
                        .parse::<u32>()
                        .map_err(|_| ScramError::MalformedServerMessage("invalid iteration count".into()))?;
                    iterations = Some(i);
                }
                "e" => return Err(ScramError::ServerError(v.to_string())),
                _ => {}
            }
        }

        let server_nonce = server_nonce
            .ok_or_else(|| ScramError::MalformedServerMessage("missing server nonce 'r'".into()))?;
        if !server_nonce.starts_with(&self.client_nonce) || server_nonce.len() <= self.client_nonce.len() {
            return Err(ScramError::NonceMismatch);
        }

        let i = iterations.ok_or_else(|| ScramError::MalformedServerMessage("missing iterations 'i'".into()))?;
        if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&i) {
            return Err(ScramError::InvalidIterations(i));
        }
        let iter_nz = NonZeroU32::new(i).ok_or(ScramError::InvalidIterations(i))?;

        let salt_b64 = salt_b64.ok_or_else(|| ScramError::MalformedServerMessage("missing salt 's'".into()))?;
        let salt = BASE64.decode(salt_b64.as_bytes()).map_err(|_| ScramError::InvalidSalt)?;

        let mut salted_password = [0u8; 32];
        pbkdf2::derive(PBKDF2_HMAC_SHA256, iter_nz, &salt, self.password_prep.as_bytes(), &mut salted_password);
        // Password is no longer needed once SaltedPassword is derived.
        self.password_prep.zeroize();

        let mut client_key = hmac_sha256(&salted_password, b"Client Key");
        let mut stored_key = sha256(&client_key);
        let server_key = hmac_sha256(&salted_password, b"Server Key");
        salted_password.zeroize();

        // GS2 header "n,," base64-encoded is "biws".
        let client_final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!("{},{server_first},{client_final_without_proof}", self.client_first_bare);

        let mut client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        stored_key.zeroize();

        let mut client_proof = [0u8; 32];
        for idx in 0..32 {
            client_proof[idx] = client_key[idx] ^ client_signature[idx];
        }
        client_key.zeroize();
        client_signature.zeroize();

        self.server_key = Some(server_key);
        self.auth_message = auth_message;

        let proof_b64 = BASE64.encode(&client_proof);
        client_proof.zeroize();

        Ok(format!("{client_final_without_proof},p={proof_b64}"))
    }

    /// Verify the server-final message (`v=<base64>`) against the expected `ServerSignature`
    /// using `ring::hmac::verify` (constant-time HMAC verification).
    pub(crate) fn verify_server_final(&mut self, server_final: &str) -> Result<(), ScramError> {
        let server_key = self
            .server_key
            .as_ref()
            .ok_or_else(|| ScramError::MalformedServerMessage("server-final before server-first".into()))?;

        let mut verifier_b64: Option<&str> = None;
        for part in server_final.split(',') {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| ScramError::MalformedServerMessage("missing '=' in server-final".into()))?;
            match k {
                "e" => return Err(ScramError::ServerError(v.to_string())),
                "v" => verifier_b64 = Some(v),
                _ => {}
            }
        }
        let verifier_b64 =
            verifier_b64.ok_or_else(|| ScramError::MalformedServerMessage("missing verifier 'v'".into()))?;
        let actual = BASE64.decode(verifier_b64.as_bytes()).map_err(|_| ScramError::InvalidServerSignature)?;
        let key = Key::new(HMAC_SHA256, server_key);
        verify(&key, self.auth_message.as_bytes(), &actual).map_err(|_| ScramError::InvalidServerSignature)?;
        Ok(())
    }
}

/// Escape `=` as `=3D` and `,` as `=2C` per RFC 5802 section 5.1.
pub(crate) fn escape_username(user: &str) -> String {
    let mut out = String::with_capacity(user.len());
    for ch in user.chars() {
        match ch {
            '=' => out.push_str("=3D"),
            ',' => out.push_str("=2C"),
            other => out.push(other),
        }
    }
    out
}

fn hmac_sha256(key_bytes: &[u8], data: &[u8]) -> [u8; 32] {
    let key = Key::new(HMAC_SHA256, key_bytes);
    let tag = sign(&key, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Run the full `SCRAM-SHA-256` handshake over `conn` against `auth_source`.
/// Returns `(DbError, is_auth)` on failure.
pub(crate) async fn authenticate(
    conn: &mut MongoConn,
    auth_source: &str,
    username: &str,
    password: &str,
) -> Result<(), (DbError, bool)> {
    let (mut client, client_first) =
        ScramClient::new(username, password).map_err(|e| (DbError::AccessDenied(e.to_string()), true))?;

    let start_cmd = doc! {
        "saslStart": 1i32,
        "mechanism": "SCRAM-SHA-256",
        "payload": Binary { subtype: BinarySubtype::Generic, bytes: client_first.into_bytes() },
        "autoAuthorize": 1i32,
        "options": { "skipEmptyExchange": true },
    };
    let start_reply = send_auth_cmd(conn, auth_source, &start_cmd).await?;
    let conv_id = start_reply
        .get_i32("conversationId")
        .map_err(|_| (DbError::AccessDenied("missing conversationId in saslStart reply".into()), true))?;
    let server_first_bytes = extract_payload(&start_reply)?;
    let server_first = std::str::from_utf8(&server_first_bytes)
        .map_err(|_| (DbError::AccessDenied("non-UTF-8 SCRAM server-first payload".into()), true))?;

    let client_final =
        client.process_server_first(server_first).map_err(|e| (DbError::AccessDenied(e.to_string()), true))?;

    let cont_cmd = doc! {
        "saslContinue": 1i32,
        "conversationId": conv_id,
        "payload": Binary { subtype: BinarySubtype::Generic, bytes: client_final.into_bytes() },
    };
    let cont_reply = send_auth_cmd(conn, auth_source, &cont_cmd).await?;
    let server_final_bytes = extract_payload(&cont_reply)?;
    let server_final = std::str::from_utf8(&server_final_bytes)
        .map_err(|_| (DbError::AccessDenied("non-UTF-8 SCRAM server-final payload".into()), true))?;
    client.verify_server_final(server_final).map_err(|e| (DbError::AccessDenied(e.to_string()), true))?;

    if !cont_reply.get_bool("done").unwrap_or(false) {
        let final_cmd = doc! {
            "saslContinue": 1i32,
            "conversationId": conv_id,
            "payload": Binary { subtype: BinarySubtype::Generic, bytes: Vec::new() },
        };
        let final_reply = send_auth_cmd(conn, auth_source, &final_cmd).await?;
        if !final_reply.get_bool("done").unwrap_or(false) {
            return Err((DbError::AccessDenied("SCRAM authentication did not complete".into()), true));
        }
    }
    Ok(())
}

async fn send_auth_cmd(conn: &mut MongoConn, auth_source: &str, cmd: &Document) -> Result<Document, (DbError, bool)> {
    match conn.run_command(auth_source, cmd).await {
        Ok(doc) => Ok(doc),
        Err(e) => {
            let is_auth = e.is_auth_error();
            Err((e.into_db_error(), is_auth))
        }
    }
}

fn extract_payload(reply: &Document) -> Result<Vec<u8>, (DbError, bool)> {
    match reply.get("payload") {
        Some(bson::Bson::Binary(bin)) => Ok(bin.bytes.clone()),
        _ => Err((DbError::AccessDenied("missing binary payload in SCRAM reply".into()), true)),
    }
}

#[cfg(test)]
mod tests;
