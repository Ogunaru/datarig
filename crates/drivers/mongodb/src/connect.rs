//! MongoDB connection establishment: Atlas DNS SRV/TXT discovery, TCP / SSH-tunnel dialing,
//! byte-0 TLS via `datarig_tls::Connector` (with dialed-host SNI), `hello` handshake, replica-set
//! primary discovery, `SCRAM-SHA-256` / `SCRAM-SHA-1` authentication, and `buildInfo`.

use crate::scram::{self, ScramMechanism};
use crate::target::{DEFAULT_PORT, Target};
use crate::wire::{self, MIN_WIRE_VERSION, MongoServerError, WireLimits};
use bson::{Bson, Document, doc};
use datarig_core::driver::DbError;
use datarig_core::fault::{Fault, FaultKind};
use datarig_core::profile::mongo_uri::{self, MongoHost};
use datarig_core::tls::Encryption;
use datarig_core::transport::{BoxedStream, DialError, DialerRef};
use datarig_tls::Connector;
use hickory_resolver::TokioResolver;
use std::collections::HashSet;
use std::io;
use std::time::Duration;
use tokio::net::TcpStream;

/// Overall guard timeout for opening a session.
pub(crate) const CONNECT_GUARD: Duration = Duration::from_secs(60);

/// Maximum number of replica-set primary redirects allowed per connect attempt.
const MAX_PRIMARY_HOPS: usize = 2;

/// Parsed fields of a MongoDB `hello` (or legacy `isMaster`) response.
#[derive(Clone, Debug, Default)]
pub(crate) struct HelloInfo {
    pub(crate) is_writable_primary: bool,
    pub(crate) max_wire_version: i32,
    pub(crate) max_message_size_bytes: usize,
    pub(crate) max_bson_object_size: usize,
    pub(crate) set_name: Option<String>,
    pub(crate) primary: Option<String>,
    pub(crate) hosts: Vec<String>,
    pub(crate) has_service_id: bool,
    pub(crate) sasl_supported_mechs: Vec<String>,
}

/// An active, authenticated MongoDB connection over `BoxedStream`.
pub(crate) struct MongoConn {
    stream: BoxedStream,
    tls: Option<Connector>,
    limits: WireLimits,
    next_req_id: i32,
    pub(crate) encryption: Encryption,
    pub(crate) hello: HelloInfo,
    pub(crate) version_text: Option<String>,
}

impl MongoConn {
    #[cfg(test)]
    pub(crate) fn from_stream(stream: BoxedStream) -> Self {
        Self {
            stream,
            tls: None,
            limits: WireLimits::default(),
            next_req_id: 1,
            encryption: Encryption::Plain,
            hello: HelloInfo::default(),
            version_text: None,
        }
    }

    /// Allocate the next monotonic `requestID` for `OP_MSG`.
    fn next_id(&mut self) -> i32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    /// Run a MongoDB command on `db` and return the raw reply body without checking `ok`.
    pub(crate) async fn run_command_unchecked(&mut self, db: &str, cmd: &Document) -> Result<Document, DbError> {
        let req_id = self.next_id();
        let tls = self.tls.clone();
        let limits = self.limits;
        let reply = wire::run_command_raw(&mut self.stream, req_id, db, cmd, limits, |e| {
            if let Some(c) = &tls
                && datarig_tls::problem_in_io(e, "").is_some()
            {
                return DbError::Tls(c.io_problem(e));
            }
            if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe) {
                DbError::Closed
            } else {
                DbError::Connection(Fault::io(e))
            }
        })
        .await?;
        Ok(reply.body)
    }

    /// Run a MongoDB command on `db`, checking `ok == 1` and mapping server errors to [`MongoServerError`].
    pub(crate) async fn run_command(&mut self, db: &str, cmd: &Document) -> Result<Document, CommandError> {
        let body = self.run_command_unchecked(db, cmd).await.map_err(CommandError::Transport)?;
        wire::check_ok(&body).map_err(CommandError::Server)?;
        Ok(body)
    }
}

/// Distinguishes transport/wire errors from MongoDB command-level (`ok != 1`) errors.
#[derive(Debug)]
pub(crate) enum CommandError {
    Transport(DbError),
    Server(MongoServerError),
}

impl CommandError {
    pub(crate) fn into_db_error(self) -> DbError {
        match self {
            Self::Transport(e) => e,
            Self::Server(s) => s.into_db_error(),
        }
    }

    pub(crate) fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(self, Self::Server(s) if s.is_cancelled())
    }

    pub(crate) fn is_auth_error(&self) -> bool {
        matches!(self, Self::Server(s) if s.is_auth_error())
    }
}

/// Resolve `mongodb+srv://` DNS SRV & TXT records into concrete seed hosts and merged URI options.
pub(crate) async fn resolve_srv(target: &mut Target) -> Result<(), DbError> {
    if !target.srv {
        return Ok(());
    }
    let srv_host = target.hosts[0].host.clone();
    let resolver = TokioResolver::builder_tokio()
        .map_err(|e| DbError::Connection(Fault::other(format!("DNS resolver init failed: {e}"))))?
        .build()
        .map_err(|e| DbError::Connection(Fault::other(format!("DNS resolver build failed: {e}"))))?;

    let srv_name = format!("_mongodb._tcp.{srv_host}.");
    let srv_lookup = resolver.srv_lookup(&srv_name).await.map_err(|e| {
        DbError::Connection(Fault::new(FaultKind::HostNotFound, format!("SRV lookup failed for {srv_host}: {e}")))
    })?;

    let mut seeds: Vec<(u16, u16, MongoHost)> = Vec::new();
    for rec in srv_lookup.answers() {
        let hickory_resolver::proto::rr::RData::SRV(srv) = &rec.data else { continue };
        if srv.port == 0 {
            return Err(DbError::Settings(Fault::other(format!(
                "SRV record for {srv_host} returned invalid port 0"
            ))));
        }
        let raw_target = srv.target.to_utf8();
        mongo_uri::validate_srv_target(&srv_host, &raw_target)
            .map_err(|e| DbError::Settings(Fault::other(e.to_string())))?;
        let clean_host = raw_target.strip_suffix('.').unwrap_or(&raw_target).to_string();
        seeds.push((srv.priority, srv.weight, MongoHost { host: clean_host, port: Some(srv.port) }));
    }
    if seeds.is_empty() {
        return Err(DbError::Connection(Fault::new(
            FaultKind::HostNotFound,
            format!("no SRV records found for {srv_name}"),
        )));
    }
    seeds.sort_by_key(|(prio, weight, _)| (*prio, std::cmp::Reverse(*weight)));
    let resolved_hosts: Vec<MongoHost> = seeds.into_iter().map(|(_, _, h)| h).collect();

    // Lookup optional TXT record for authSource / replicaSet / loadBalanced.
    let txt_name = format!("{srv_host}.");
    match resolver.txt_lookup(&txt_name).await {
        Ok(txt_lookup) => {
            let records: Vec<_> = txt_lookup
                .answers()
                .iter()
                .filter_map(|r| match &r.data {
                    hickory_resolver::proto::rr::RData::TXT(txt) => Some(txt),
                    _ => None,
                })
                .collect();
            if records.len() > 1 {
                return Err(DbError::Settings(Fault::other(format!(
                    "multiple TXT records ({}) returned for SRV host {srv_host}",
                    records.len()
                ))));
            }
            if let Some(txt) = records.first() {
                let joined = join_txt_chunks(&txt.txt_data)?;
                target.apply_txt_options(&joined)?;
            }
        }
        Err(e) => {
            if !e.is_no_records_found() && !e.is_nx_domain() {
                return Err(DbError::Connection(Fault::other(format!("TXT lookup failed for {srv_host}: {e}"))));
            }
        }
    }

    target.hosts = resolved_hosts;
    // After SRV expansion, loadBalanced=true requires at most 1 resolved host per MongoDB spec.
    if target.load_balanced && target.hosts.len() > 1 {
        return Err(DbError::Settings(Fault::other(
            "loadBalanced=true requires a single resolved SRV host",
        )));
    }
    Ok(())
}

/// Concatenate multiple character-strings within a single DNS TXT RR per RFC 7208 / MongoDB spec.
pub(crate) fn join_txt_chunks(chunks: &[Box<[u8]>]) -> Result<String, DbError> {
    let mut joined = String::new();
    for chunk in chunks {
        let part = std::str::from_utf8(chunk)
            .map_err(|_| DbError::Settings(Fault::other("DNS TXT record contains non-UTF-8 bytes")))?;
        joined.push_str(part);
    }
    Ok(joined)
}

/// Connect, perform `hello` + optional RS primary discovery, authenticate with negotiated SCRAM
/// (`SCRAM-SHA-256` or `SCRAM-SHA-1`), and fetch `buildInfo`. Returns `(DbError, is_auth)` on
/// failure.
pub(crate) async fn open(
    target: &Target,
    dialer: Option<&DialerRef>,
    app_name: &str,
) -> Result<MongoConn, (DbError, bool)> {
    let mut resolved = target.clone();
    resolve_srv(&mut resolved).await.map_err(|e| (e, false))?;

    let effective_app_name = clamp_app_name(
        resolved
            .app_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| (!app_name.is_empty()).then_some(app_name))
            .unwrap_or("datarig"),
    );

    let mut conn = if resolved.direct_connection || resolved.load_balanced {
        let seed = &resolved.hosts[0];
        let c = dial_and_hello(&resolved, seed, dialer, effective_app_name).await.map_err(|e| (e, false))?;
        validate_hello_constraints(&resolved, &c.hello).map_err(|e| (e, false))?;
        c
    } else {
        discover_primary(&resolved, dialer, effective_app_name).await.map_err(|e| (e, false))?
    };

    // Authenticate with negotiated SCRAM mechanism when a username is configured.
    if !resolved.user.is_empty() {
        let password = match &resolved.password {
            Some(pw) => pw.as_str(),
            None => return Err((DbError::PasswordNeeded, true)),
        };
        let mechanism = negotiate_scram_mechanism(resolved.auth_mechanism, &conn.hello);
        scram::authenticate(&mut conn, mechanism, &resolved.auth_source, &resolved.user, password).await?;
    }

    // Best-effort buildInfo for server version facts.
    conn.version_text = fetch_build_info(&mut conn, &resolved.database).await;

    Ok(conn)
}

async fn discover_primary(
    target: &Target,
    dialer: Option<&DialerRef>,
    app_name: &str,
) -> Result<MongoConn, DbError> {
    let mut tried: HashSet<(String, u16)> = HashSet::new();
    let mut queue: Vec<MongoHost> = target.hosts.clone();
    let mut last_err: Option<DbError> = None;
    let mut hops = 0usize;

    while let Some(seed) = queue.first().cloned() {
        queue.remove(0);
        let key = (seed.host.to_ascii_lowercase(), seed.port.unwrap_or(DEFAULT_PORT));
        if !tried.insert(key) {
            continue;
        }
        let conn = match dial_and_hello(target, &seed, dialer, app_name).await {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        if let Err(e) = validate_hello_constraints(target, &conn.hello) {
            last_err = Some(e);
            continue;
        }

        // Standalone or writable primary: ready to use.
        if conn.hello.is_writable_primary || conn.hello.set_name.is_none() {
            return Ok(conn);
        }

        // Replica set secondary/arbiter: hop to advertised primary if bounded.
        if let Some(primary_str) = &conn.hello.primary
            && hops < MAX_PRIMARY_HOPS
            && let Ok(primary_host) = parse_host_port(primary_str)
        {
            hops += 1;
            let pkey = (primary_host.host.to_ascii_lowercase(), primary_host.port.unwrap_or(DEFAULT_PORT));
            if !tried.contains(&pkey) {
                queue.insert(0, primary_host);
            }
        }
        for member in &conn.hello.hosts {
            if let Ok(mh) = parse_host_port(member) {
                let mkey = (mh.host.to_ascii_lowercase(), mh.port.unwrap_or(DEFAULT_PORT));
                if !tried.contains(&mkey) {
                    queue.push(mh);
                }
            }
        }
        last_err = Some(DbError::Connection(Fault::other(
            "connected replica set member is not a writable primary",
        )));
    }

    Err(last_err.unwrap_or_else(|| {
        DbError::Connection(Fault::other("no writable MongoDB primary reachable"))
    }))
}

async fn dial_and_hello(
    target: &Target,
    host_entry: &MongoHost,
    dialer: Option<&DialerRef>,
    app_name: &str,
) -> Result<MongoConn, DbError> {
    let host = host_entry.host.as_str();
    let port = host_entry.port.unwrap_or(DEFAULT_PORT);
    let raw_stream = dial_stream(host, port, target.connect_timeout, dialer).await?;

    // Always pass the dialed MongoDB hostname as the TLS SNI/cert verification target.
    let connector = Connector::new(&target.tls, host).map_err(DbError::Tls)?;
    let (stream, encryption) = match &connector {
        Some(c) => {
            let tls_stream = tokio::time::timeout(target.connect_timeout, c.connect(raw_stream))
                .await
                .map_err(|_| DbError::NoAnswer(target.connect_timeout))?
                .map_err(DbError::Tls)?;
            let enc = c.encryption(&tls_stream);
            (Box::new(tls_stream) as BoxedStream, enc)
        }
        None => (raw_stream, Encryption::Plain),
    };

    let mut conn = MongoConn {
        stream,
        tls: connector,
        limits: WireLimits::default(),
        next_req_id: 1,
        encryption,
        hello: HelloInfo::default(),
        version_text: None,
    };

    let sasl_user = (!target.user.is_empty()).then(|| format!("{}.{}", target.auth_source, target.user));
    let hello_doc = send_hello(&mut conn, app_name, target.load_balanced, sasl_user.as_deref()).await?;
    let info = parse_hello(&hello_doc)?;

    if info.max_wire_version < MIN_WIRE_VERSION {
        return Err(DbError::VersionUnsupported {
            server: format!("MongoDB wire version {}", info.max_wire_version),
            needed: "MongoDB 3.6 (wire version 6)".to_string(),
        });
    }

    conn.limits = WireLimits {
        max_message_size: info.max_message_size_bytes.clamp(1024 * 1024, 256 * 1024 * 1024),
        max_bson_size: info.max_bson_object_size.clamp(1024 * 1024, 64 * 1024 * 1024),
    };
    conn.hello = info;
    Ok(conn)
}

async fn dial_stream(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    dialer: Option<&DialerRef>,
) -> Result<BoxedStream, DbError> {
    if let Some(d) = dialer {
        match tokio::time::timeout(connect_timeout, d.dial(host, port)).await {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(e)) => Err(DbError::Transport(e)),
            Err(_) => Err(DbError::Transport(DialError::Timeout(connect_timeout))),
        }
    } else {
        let connect_fut = TcpStream::connect((host, port));
        let tcp = match tokio::time::timeout(connect_timeout, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(map_tcp_error(&e)),
            Err(_) => return Err(DbError::NoAnswer(connect_timeout)),
        };
        let _ = tcp.set_nodelay(true);
        Ok(Box::new(tcp) as BoxedStream)
    }
}

fn map_tcp_error(e: &io::Error) -> DbError {
    let msg = e.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("no such host")
    {
        DbError::Connection(Fault::new(FaultKind::HostNotFound, msg))
    } else {
        DbError::Connection(Fault::io(e))
    }
}

async fn send_hello(
    conn: &mut MongoConn,
    app_name: &str,
    load_balanced: bool,
    sasl_user: Option<&str>,
) -> Result<Document, DbError> {
    let client_doc = doc! {
        "application": { "name": app_name },
        "driver": { "name": "datarig", "version": env!("CARGO_PKG_VERSION") },
        "os": { "type": std::env::consts::OS, "architecture": std::env::consts::ARCH },
    };

    let mut cmd = doc! {
        "hello": 1i32,
        "client": client_doc.clone(),
    };
    if load_balanced {
        cmd.insert("loadBalanced", true);
    }
    if let Some(su) = sasl_user {
        cmd.insert("saslSupportedMechs", su);
    }

    match conn.run_command("admin", &cmd).await {
        Ok(reply) => Ok(reply),
        Err(CommandError::Server(s)) if s.code == Some(MongoServerError::COMMAND_NOT_FOUND) && !load_balanced => {
            // Legacy MongoDB 3.6–4.4 fallback (`isMaster`).
            let mut legacy = doc! {
                "isMaster": 1i32,
                "helloOk": true,
                "client": client_doc,
            };
            if let Some(su) = sasl_user {
                legacy.insert("saslSupportedMechs", su);
            }
            conn.run_command("admin", &legacy).await.map_err(CommandError::into_db_error)
        }
        Err(e) => Err(e.into_db_error()),
    }
}

/// Choose the SCRAM mechanism per the MongoDB Authentication Specification:
/// explicit `authMechanism` wins; otherwise use `SCRAM-SHA-256` only when advertised in
/// `hello.saslSupportedMechs`, falling back to `SCRAM-SHA-1`.
pub(crate) fn negotiate_scram_mechanism(explicit: Option<ScramMechanism>, hello: &HelloInfo) -> ScramMechanism {
    if let Some(mech) = explicit {
        return mech;
    }
    if hello.sasl_supported_mechs.iter().any(|m| m.eq_ignore_ascii_case("SCRAM-SHA-256")) {
        ScramMechanism::Sha256
    } else {
        ScramMechanism::Sha1
    }
}

/// Clamp `client.application.name` to MongoDB's 128-byte UTF-8 handshake limit without splitting
/// a multi-byte character.
pub(crate) fn clamp_app_name(name: &str) -> &str {
    const MAX_APP_NAME_BYTES: usize = 128;
    if name.len() <= MAX_APP_NAME_BYTES {
        return name;
    }
    let mut end = MAX_APP_NAME_BYTES;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

pub(crate) fn parse_hello(doc: &Document) -> Result<HelloInfo, DbError> {
    let is_writable_primary =
        doc.get_bool("isWritablePrimary").ok().or_else(|| doc.get_bool("ismaster").ok()).unwrap_or(false);
    let max_wire_version = doc.get_i32("maxWireVersion").unwrap_or(0);
    let max_message_size_bytes = doc
        .get_i32("maxMessageSizeBytes")
        .ok()
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(wire::DEFAULT_MAX_MESSAGE_SIZE);
    let max_bson_object_size = doc
        .get_i32("maxBsonObjectSize")
        .ok()
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(wire::DEFAULT_MAX_BSON_OBJECT_SIZE);
    let set_name = doc.get_str("setName").ok().filter(|s| !s.is_empty()).map(str::to_string);
    let primary = doc.get_str("primary").ok().filter(|s| !s.is_empty()).map(str::to_string);
    let hosts = doc
        .get_array("hosts")
        .ok()
        .map(|arr| arr.iter().filter_map(Bson::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let has_service_id = doc.get("serviceId").is_some();
    let sasl_supported_mechs = doc
        .get_array("saslSupportedMechs")
        .ok()
        .map(|arr| arr.iter().filter_map(Bson::as_str).map(str::to_string).collect())
        .unwrap_or_default();

    Ok(HelloInfo {
        is_writable_primary,
        max_wire_version,
        max_message_size_bytes,
        max_bson_object_size,
        set_name,
        primary,
        hosts,
        has_service_id,
        sasl_supported_mechs,
    })
}

pub(crate) fn validate_hello_constraints(target: &Target, hello: &HelloInfo) -> Result<(), DbError> {
    if target.load_balanced && !hello.has_service_id {
        return Err(DbError::Connection(Fault::other(
            "loadBalanced=true requested, but server hello reply did not include serviceId",
        )));
    }
    if let Some(expected_rs) = &target.replica_set {
        match &hello.set_name {
            Some(actual) if actual == expected_rs => {}
            Some(actual) => {
                return Err(DbError::Connection(Fault::other(format!(
                    "replicaSet mismatch: expected '{expected_rs}', server reported '{actual}'"
                ))));
            }
            None => {
                return Err(DbError::Connection(Fault::other(format!(
                    "replicaSet '{expected_rs}' requested, but server is not part of a replica set"
                ))));
            }
        }
    }
    Ok(())
}

async fn fetch_build_info(conn: &mut MongoConn, fallback_db: &str) -> Option<String> {
    let cmd = doc! { "buildInfo": 1i32 };
    if let Ok(reply) = conn.run_command("admin", &cmd).await
        && let Ok(ver) = reply.get_str("version")
    {
        return Some(ver.to_string());
    }
    if !fallback_db.is_empty()
        && fallback_db != "admin"
        && let Ok(reply) = conn.run_command(fallback_db, &cmd).await
        && let Ok(ver) = reply.get_str("version")
    {
        return Some(ver.to_string());
    }
    None
}

/// Parse a `host:port` or `[ipv6]:port` string returned in `hello.primary` or `hello.hosts`.
pub(crate) fn parse_host_port(raw: &str) -> Result<MongoHost, DbError> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest
            .split_once(']')
            .ok_or_else(|| DbError::Connection(Fault::other(format!("invalid IPv6 host: {raw}"))))?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(
                p.parse::<u16>()
                    .map_err(|_| DbError::Connection(Fault::other(format!("invalid port in {raw}"))))?,
            ),
            None => None,
        };
        Ok(MongoHost { host: h.to_string(), port })
    } else if let Some((h, p)) = s.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| DbError::Connection(Fault::other(format!("invalid port in {raw}"))))?;
        Ok(MongoHost { host: h.to_string(), port: Some(port) })
    } else {
        Ok(MongoHost { host: s.to_string(), port: None })
    }
}

#[cfg(test)]
mod tests;
