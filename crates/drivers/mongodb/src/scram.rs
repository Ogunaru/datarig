//! Pure-Rust `SCRAM-SHA-256` (RFC 5802 / RFC 7677) and MongoDB `SCRAM-SHA-1` (RFC 5802 +
//! MongoDB MD5 password digest) authentication over `saslStart` / `saslContinue`, using `ring`,
//! `stringprep::saslprep`, `data_encoding`, and `zeroize`.

use crate::connect::MongoConn;
use bson::{Binary, Document, doc, spec::BinarySubtype};
use data_encoding::BASE64;
use datarig_core::driver::DbError;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, SHA256, digest};
use ring::hmac::{HMAC_SHA1_FOR_LEGACY_USE_ONLY, HMAC_SHA256, Key, sign, verify};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA1, PBKDF2_HMAC_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use std::num::NonZeroU32;
use zeroize::Zeroize;

/// Minimum PBKDF2 iteration count accepted from the server (RFC 5802 / RFC 7677 / MongoDB spec).
pub(crate) const MIN_ITERATIONS: u32 = 4096;

/// Upper bound on PBKDF2 iterations to guard against DoS from a malicious server.
pub(crate) const MAX_ITERATIONS: u32 = 1_000_000;

/// Supported MongoDB SCRAM mechanisms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScramMechanism {
    Sha256,
    Sha1,
}

impl ScramMechanism {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "SCRAM-SHA-256",
            Self::Sha1 => "SCRAM-SHA-1",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("SCRAM-SHA-256") {
            Some(Self::Sha256)
        } else if raw.eq_ignore_ascii_case("SCRAM-SHA-1") {
            Some(Self::Sha1)
        } else {
            None
        }
    }
}

/// Errors raised during SCRAM protocol execution.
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

/// Stateful SCRAM client exchange (`SCRAM-SHA-256` or `SCRAM-SHA-1`). Sensitive material is
/// zeroized on drop.
pub(crate) struct ScramClient {
    mechanism: ScramMechanism,
    client_nonce: String,
    client_first_bare: String,
    password_input: String,
    server_key: Option<Vec<u8>>,
    auth_message: String,
}

impl Drop for ScramClient {
    fn drop(&mut self) {
        self.password_input.zeroize();
        self.auth_message.zeroize();
        if let Some(key) = &mut self.server_key {
            key.zeroize();
        }
    }
}

impl ScramClient {
    /// Start a new SCRAM exchange with a freshly generated 24-byte random nonce.
    pub(crate) fn new(mechanism: ScramMechanism, username: &str, password: &str) -> Result<(Self, String), ScramError> {
        let mut nonce_bytes = [0u8; 24];
        SystemRandom::new().fill(&mut nonce_bytes).map_err(|_| ScramError::RngFailed)?;
        let client_nonce = BASE64.encode(&nonce_bytes);
        Self::with_nonce(mechanism, username, password, client_nonce)
    }

    /// Start a new SCRAM exchange with a caller-supplied client nonce (for RFC / spec vectors).
    pub(crate) fn with_nonce(
        mechanism: ScramMechanism,
        username: &str,
        password: &str,
        client_nonce: String,
    ) -> Result<(Self, String), ScramError> {
        if username.contains('\0') || password.contains('\0') {
            return Err(ScramError::NullByteInCredential);
        }
        let (escaped_user, password_input) = match mechanism {
            ScramMechanism::Sha256 => {
                let user_prep = stringprep::saslprep(username).map_err(|e| ScramError::SaslPrep(e.to_string()))?;
                let pw_prep =
                    stringprep::saslprep(password).map_err(|e| ScramError::SaslPrep(e.to_string()))?.into_owned();
                (escape_username(&user_prep), pw_prep)
            }
            ScramMechanism::Sha1 => {
                // Per the MongoDB SCRAM-SHA-1 specification, the password is NOT passed through
                // SASLprep; instead PBKDF2 uses the lowercase hex MD5 of "<user>:mongo:<password>".
                let mut raw = format!("{username}:mongo:{password}");
                let digest_hex = md5_hex(raw.as_bytes());
                raw.zeroize();
                (escape_username(username), digest_hex)
            }
        };
        let client_first_bare = format!("n={escaped_user},r={client_nonce}");
        let client_first_msg = format!("n,,{client_first_bare}");
        Ok((
            Self {
                mechanism,
                client_nonce,
                client_first_bare,
                password_input,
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

        // GS2 header "n,," base64-encoded is "biws".
        let client_final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!("{},{server_first},{client_final_without_proof}", self.client_first_bare);

        let (proof_b64, server_key) = match self.mechanism {
            ScramMechanism::Sha256 => {
                let mut salted_password = [0u8; 32];
                pbkdf2::derive(PBKDF2_HMAC_SHA256, iter_nz, &salt, self.password_input.as_bytes(), &mut salted_password);
                self.password_input.zeroize();

                let mut client_key = hmac_sha256(&salted_password, b"Client Key");
                let mut stored_key = sha256(&client_key);
                let server_key = hmac_sha256(&salted_password, b"Server Key");
                salted_password.zeroize();

                let mut client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
                stored_key.zeroize();

                let mut client_proof = [0u8; 32];
                for idx in 0..32 {
                    client_proof[idx] = client_key[idx] ^ client_signature[idx];
                }
                client_key.zeroize();
                client_signature.zeroize();

                let proof = BASE64.encode(&client_proof);
                client_proof.zeroize();
                (proof, server_key.to_vec())
            }
            ScramMechanism::Sha1 => {
                let mut salted_password = [0u8; 20];
                pbkdf2::derive(PBKDF2_HMAC_SHA1, iter_nz, &salt, self.password_input.as_bytes(), &mut salted_password);
                self.password_input.zeroize();

                let mut client_key = hmac_sha1(&salted_password, b"Client Key");
                let mut stored_key = sha1(&client_key);
                let server_key = hmac_sha1(&salted_password, b"Server Key");
                salted_password.zeroize();

                let mut client_signature = hmac_sha1(&stored_key, auth_message.as_bytes());
                stored_key.zeroize();

                let mut client_proof = [0u8; 20];
                for idx in 0..20 {
                    client_proof[idx] = client_key[idx] ^ client_signature[idx];
                }
                client_key.zeroize();
                client_signature.zeroize();

                let proof = BASE64.encode(&client_proof);
                client_proof.zeroize();
                (proof, server_key.to_vec())
            }
        };

        self.server_key = Some(server_key);
        self.auth_message = auth_message;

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
        let alg = match self.mechanism {
            ScramMechanism::Sha256 => HMAC_SHA256,
            ScramMechanism::Sha1 => HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        };
        let key = Key::new(alg, server_key);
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

fn hmac_sha1(key_bytes: &[u8], data: &[u8]) -> [u8; 20] {
    let key = Key::new(HMAC_SHA1_FOR_LEGACY_USE_ONLY, key_bytes);
    let tag = sign(&key, data);
    let mut out = [0u8; 20];
    out.copy_from_slice(tag.as_ref());
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let d = digest(&SHA1_FOR_LEGACY_USE_ONLY, data);
    let mut out = [0u8; 20];
    out.copy_from_slice(d.as_ref());
    out
}

/// Pure-Rust RFC 1321 MD5 returning lowercase 32-character hex, used strictly for MongoDB's
/// `SCRAM-SHA-1` password digest (`md5("<user>:mongo:<password>")`).
pub(crate) fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14,
        20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6,
        10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8,
        0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340,
        0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87,
        0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
        0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039,
        0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92,
        0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0): (u32, u32, u32, u32) = (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476);
    let mut m = [0u32; 16];
    for chunk in msg.chunks_exact(64) {
        for (slot, word) in m.iter_mut().zip(chunk.chunks_exact(4)) {
            *slot = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    msg.zeroize();
    m.zeroize();

    let mut digest_bytes = [0u8; 16];
    digest_bytes[0..4].copy_from_slice(&a0.to_le_bytes());
    digest_bytes[4..8].copy_from_slice(&b0.to_le_bytes());
    digest_bytes[8..12].copy_from_slice(&c0.to_le_bytes());
    digest_bytes[12..16].copy_from_slice(&d0.to_le_bytes());

    let mut hex = String::with_capacity(32);
    for b in digest_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    digest_bytes.zeroize();
    hex
}

/// Run the full SCRAM handshake over `conn` against `auth_source` using `mechanism`.
/// Returns `(DbError, is_auth)` on failure.
pub(crate) async fn authenticate(
    conn: &mut MongoConn,
    mechanism: ScramMechanism,
    auth_source: &str,
    username: &str,
    password: &str,
) -> Result<(), (DbError, bool)> {
    let (mut client, client_first) =
        ScramClient::new(mechanism, username, password).map_err(|e| (DbError::AccessDenied(e.to_string()), true))?;

    let mut start_cmd = doc! {
        "saslStart": 1i32,
        "mechanism": mechanism.as_str(),
        "payload": Binary { subtype: BinarySubtype::Generic, bytes: client_first.into_bytes() },
        "autoAuthorize": 1i32,
    };
    if conn.hello.max_wire_version >= 7 {
        start_cmd.insert("options", doc! { "skipEmptyExchange": true });
    }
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
