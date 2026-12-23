//! Connection target parsed from a [`ConnectionConfig`] (either a `mongodb://` / `mongodb+srv://`
//! DSN or structured profile fields), with SSH tunnel, `loadBalanced`, and TLS validations.

use crate::scram::ScramMechanism;
use datarig_core::driver::DbError;
use datarig_core::fault::Fault;
use datarig_core::profile::ConnectionConfig;
use datarig_core::profile::mongo_uri::{self, MongoHost, MongoUri};
use datarig_core::tls::{TlsMode, TlsProblem, TlsSettings};
use std::fmt;
use std::time::Duration;

/// Default MongoDB TCP port when omitted from a host entry or profile.
pub(crate) const DEFAULT_PORT: u16 = 27017;

/// Default connect timeout per host dial/handshake when `connectTimeoutMS` is unset.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolved MongoDB connection target ready for SRV discovery / dialing.
#[derive(Clone)]
pub(crate) struct Target {
    pub(crate) srv: bool,
    pub(crate) hosts: Vec<MongoHost>,
    pub(crate) user: String,
    pub(crate) password: Option<String>,
    pub(crate) database: String,
    pub(crate) auth_source: String,
    pub(crate) auth_mechanism: Option<ScramMechanism>,
    pub(crate) replica_set: Option<String>,
    pub(crate) direct_connection: bool,
    pub(crate) load_balanced: bool,
    pub(crate) app_name: Option<String>,
    pub(crate) connect_timeout: Duration,
    pub(crate) socket_timeout: Option<Duration>,
    pub(crate) tls: TlsSettings,
    pub(crate) tunneled: bool,
    /// Original parsed URI kept for TXT option merging when `srv == true`.
    pub(crate) uri: MongoUri,
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pw = self.password.as_deref().map(|s| if s.is_empty() { "<unset>" } else { "<redacted>" });
        f.debug_struct("Target")
            .field("srv", &self.srv)
            .field("hosts", &self.hosts)
            .field("user", &self.user)
            .field("password", &pw)
            .field("database", &self.database)
            .field("auth_source", &self.auth_source)
            .field("auth_mechanism", &self.auth_mechanism)
            .field("replica_set", &self.replica_set)
            .field("direct_connection", &self.direct_connection)
            .field("load_balanced", &self.load_balanced)
            .field("app_name", &self.app_name)
            .field("connect_timeout", &self.connect_timeout)
            .field("socket_timeout", &self.socket_timeout)
            .field("tls", &self.tls)
            .field("tunneled", &self.tunneled)
            .finish()
    }
}

impl Target {
    /// Build a [`Target`] from a [`ConnectionConfig`] and whether a tunnel/dialer is active.
    pub(crate) fn from_config(cfg: &ConnectionConfig, has_dialer: bool) -> Result<Self, DbError> {
        let tunneled = has_dialer || cfg.tunnel.is_some() || cfg.inline_ssh().is_some();
        let tls = cfg.tls().map_err(DbError::Tls)?;
        if tls.mode == TlsMode::Prefer {
            return Err(DbError::Tls(TlsProblem::UnknownMode("prefer".to_string())));
        }

        let mut uri = match cfg.dsn.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(dsn) => mongo_uri::parse(dsn).map_err(|e| DbError::Settings(Fault::other(e.to_string())))?,
            None => {
                let host = if cfg.host.trim().is_empty() { "127.0.0.1".to_string() } else { cfg.host.trim().to_string() };
                let port = if cfg.port == 0 { DEFAULT_PORT } else { cfg.port };
                MongoUri {
                    srv: false,
                    user: cfg.user.clone(),
                    password: (!cfg.password.is_empty()).then(|| cfg.password.clone()),
                    hosts: vec![MongoHost { host, port: Some(port) }],
                    database: cfg.database.clone(),
                    params: Vec::new(),
                }
            }
        };

        if uri.user.is_empty() && !cfg.user.is_empty() {
            uri.user = cfg.user.clone();
        }
        if uri.password.is_none() && !cfg.password.is_empty() {
            uri.password = Some(cfg.password.clone());
        }
        if uri.database.is_empty() && !cfg.database.is_empty() {
            uri.database = cfg.database.clone();
        }

        if tunneled && uri.srv {
            return Err(DbError::Settings(Fault::other(
                "mongodb+srv:// cannot be used over an SSH tunnel; specify a single direct host instead",
            )));
        }

        let target = Self::from_uri(uri, tls, tunneled)?;
        target.validate()?;
        Ok(target)
    }

    fn from_uri(uri: MongoUri, tls: TlsSettings, tunneled: bool) -> Result<Self, DbError> {
        let explicit_direct = parse_opt_bool(uri.param("directConnection"), "directConnection")?;
        let load_balanced = parse_opt_bool(uri.param("loadBalanced"), "loadBalanced")?.unwrap_or(false);
        let replica_set = uri.param("replicaSet").filter(|s| !s.is_empty()).map(str::to_string);
        let app_name = uri.param("appName").filter(|s| !s.is_empty()).map(str::to_string);
        let connect_timeout = parse_opt_ms(uri.param("connectTimeoutMS"), "connectTimeoutMS")?
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
        let socket_timeout = parse_opt_ms(uri.param("socketTimeoutMS"), "socketTimeoutMS")?;
        let auth_source = uri.auth_source().to_string();
        let auth_mechanism = match uri.param("authMechanism").filter(|s| !s.is_empty()) {
            Some(raw) => Some(ScramMechanism::parse(raw).ok_or_else(|| {
                DbError::Settings(Fault::other(format!(
                    "unsupported MongoDB authMechanism '{raw}' (supported: SCRAM-SHA-256, SCRAM-SHA-1)"
                )))
            })?),
            None => None,
        };

        // Over an SSH tunnel we must never re-dial RS members outside the single-host tunnel,
        // so directConnection is enforced unless loadBalanced was explicitly requested (which
        // is already pinned to a single connection and rejected if directConnection=true).
        let direct_connection = if tunneled && !load_balanced {
            true
        } else {
            explicit_direct.unwrap_or(false)
        };

        Ok(Self {
            srv: uri.srv,
            hosts: uri.hosts.clone(),
            user: uri.user.clone(),
            password: uri.password.clone(),
            database: uri.database.clone(),
            auth_source,
            auth_mechanism,
            replica_set,
            direct_connection,
            load_balanced,
            app_name,
            connect_timeout,
            socket_timeout,
            tls,
            tunneled,
            uri,
        })
    }

    /// Merge options discovered from a DNS TXT record (URI options always win) and re-validate.
    pub(crate) fn apply_txt_options(&mut self, txt: &str) -> Result<(), DbError> {
        self.uri.merge_txt_options(txt).map_err(|e| DbError::Settings(Fault::other(e.to_string())))?;
        let refreshed = Self::from_uri(self.uri.clone(), self.tls.clone(), self.tunneled)?;
        self.auth_source = refreshed.auth_source;
        self.replica_set = refreshed.replica_set;
        self.direct_connection = refreshed.direct_connection;
        self.load_balanced = refreshed.load_balanced;
        self.validate()
    }

    /// Validate MongoDB URI option combinations per the MongoDB connection string & load-balancer
    /// specifications.
    pub(crate) fn validate(&self) -> Result<(), DbError> {
        if self.hosts.is_empty() {
            return Err(DbError::Settings(Fault::other("no MongoDB hosts specified")));
        }
        if self.srv && self.direct_connection {
            return Err(DbError::Settings(Fault::other(
                "directConnection=true cannot be combined with mongodb+srv://",
            )));
        }
        if self.direct_connection && self.hosts.len() > 1 {
            return Err(DbError::Settings(Fault::other(
                "directConnection=true cannot be combined with multiple hosts",
            )));
        }
        if self.load_balanced {
            if self.replica_set.is_some() {
                return Err(DbError::Settings(Fault::other(
                    "loadBalanced=true cannot be combined with replicaSet",
                )));
            }
            if self.direct_connection {
                return Err(DbError::Settings(Fault::other(
                    "loadBalanced=true cannot be combined with directConnection=true",
                )));
            }
            if !self.srv && self.hosts.len() > 1 {
                return Err(DbError::Settings(Fault::other(
                    "loadBalanced=true cannot be combined with multiple seed hosts",
                )));
            }
        }
        Ok(())
    }

    /// Resolve the active database for a session under `Hierarchy::SchemaOnly`:
    /// `opts.context.schema`, else `opts.context.database`, else target database, else `"admin"`.
    pub(crate) fn active_database(&self, ctx_database: Option<&str>, ctx_schema: Option<&str>) -> String {
        ctx_schema
            .filter(|s| !s.is_empty())
            .or_else(|| ctx_database.filter(|s| !s.is_empty()))
            .or_else(|| (!self.database.is_empty()).then_some(self.database.as_str()))
            .unwrap_or("admin")
            .to_string()
    }
}

fn parse_opt_bool(raw: Option<&str>, key: &str) -> Result<Option<bool>, DbError> {
    let Some(v) = raw else { return Ok(None) };
    if v.eq_ignore_ascii_case("true") {
        Ok(Some(true))
    } else if v.eq_ignore_ascii_case("false") {
        Ok(Some(false))
    } else {
        Err(DbError::Settings(Fault::other(format!("invalid boolean for {key}: {v}"))))
    }
}

fn parse_opt_ms(raw: Option<&str>, key: &str) -> Result<Option<Duration>, DbError> {
    let Some(v) = raw.filter(|s| !s.is_empty()) else { return Ok(None) };
    let ms: u64 = v
        .parse()
        .map_err(|_| DbError::Settings(Fault::other(format!("invalid millisecond value for {key}: {v}"))))?;
    Ok((ms > 0).then(|| Duration::from_millis(ms)))
}

#[cfg(test)]
mod tests;
