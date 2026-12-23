//! MongoDB connection URI parser (`mongodb://` and `mongodb+srv://`), including Atlas SRV
//! seedlist security checks and TXT option merging.
//!
//! Pure Rust with zero external dependencies. Passwords are redacted by the manual [`fmt::Debug`]
//! implementation on [`MongoUri`], matching [`crate::profile::dsn::Dsn`].

use std::fmt;

/// A single host entry in a MongoDB connection URI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MongoHost {
    pub host: String,
    pub port: Option<u16>,
}

/// A parsed `mongodb://` or `mongodb+srv://` URI.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct MongoUri {
    pub srv: bool,
    pub user: String,
    pub password: Option<String>,
    pub hosts: Vec<MongoHost>,
    pub database: String,
    /// Query parameters in order, percent-decoded.
    pub params: Vec<(String, String)>,
}

/// Manual impl (instead of `#[derive(Debug)]`) so `{:?}` never prints the plaintext password or
/// `tlsCertificateKeyFilePassword` query parameter.
impl fmt::Debug for MongoUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |s: &str| if s.is_empty() { "<unset>" } else { "<redacted>" };
        let redacted = self.password.as_deref().map(redact);
        let params: Vec<(&str, &str)> = self
            .params
            .iter()
            .map(|(k, v)| {
                let shown = if k.eq_ignore_ascii_case("tlsCertificateKeyFilePassword") {
                    redact(v)
                } else {
                    v.as_str()
                };
                (k.as_str(), shown)
            })
            .collect();
        f.debug_struct("MongoUri")
            .field("srv", &self.srv)
            .field("user", &self.user)
            .field("password", &redacted)
            .field("hosts", &self.hosts)
            .field("database", &self.database)
            .field("params", &params)
            .finish()
    }
}

/// Errors produced when parsing a MongoDB URI, validating an SRV target, or merging TXT options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MongoUriError {
    /// Does not start with `mongodb://` or `mongodb+srv://`.
    Scheme,
    /// Port is not a number in `1..=65535`.
    Port(String),
    /// Malformed `%XX` escape or escape that is not valid UTF-8.
    Encoding,
    /// Empty host list, empty host entry, unbalanced `[` / `]`, or bare IPv6 address.
    Host(String),
    /// `mongodb+srv://` URIs must not specify an explicit port.
    SrvPortNotAllowed,
    /// `mongodb+srv://` URIs must specify exactly one host.
    SrvMultipleHosts,
    /// `mongodb+srv://` host must have at least 3 dot-separated non-empty labels without a
    /// trailing dot.
    SrvInvalidHost(String),
    /// An SRV record target does not share the parent domain of the SRV host.
    SrvTargetDomainMismatch { host: String, target: String },
    /// A DNS TXT record contained an option not permitted by the MongoDB SRV spec.
    TxtOptionNotAllowed(String),
    /// A DNS TXT record could not be parsed as `key=value` pairs joined by `&`.
    TxtMalformed(String),
}

impl fmt::Display for MongoUriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scheme => f.write_str("URI must start with mongodb:// or mongodb+srv://"),
            Self::Port(p) => write!(f, "invalid port: {p}"),
            Self::Encoding => f.write_str("invalid percent-encoding"),
            Self::Host(h) => write!(f, "invalid host: {h}"),
            Self::SrvPortNotAllowed => f.write_str("mongodb+srv:// URI must not specify a port"),
            Self::SrvMultipleHosts => f.write_str("mongodb+srv:// URI must specify a single host"),
            Self::SrvInvalidHost(h) => write!(f, "invalid mongodb+srv:// host: {h}"),
            Self::SrvTargetDomainMismatch { host, target } => {
                write!(f, "SRV target {target} does not match parent domain of {host}")
            }
            Self::TxtOptionNotAllowed(k) => write!(f, "TXT option not allowed: {k}"),
            Self::TxtMalformed(s) => write!(f, "malformed TXT options: {s}"),
        }
    }
}

impl std::error::Error for MongoUriError {}

const ALLOWED_TXT_OPTIONS: [&str; 3] = ["authSource", "replicaSet", "loadBalanced"];

impl MongoUri {
    /// Look up query parameter `key` case-insensitively (matching MongoDB URI option rules).
    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// Whether TLS is enabled.
    ///
    /// Explicit `tls` options take precedence over legacy `ssl` options (both matched
    /// case-insensitively). If the chosen option is present, returns `false` only when every
    /// occurrence is `"false"` (case-insensitive); `"true"`, unrecognized values (e.g. `yes`),
    /// and conflicting duplicates fail closed to `true`. When neither option is set, defaults
    /// to `self.srv` so Atlas `mongodb+srv://` connections default TLS ON.
    pub fn effective_tls(&self) -> bool {
        let eval = |key: &str| -> Option<bool> {
            let mut seen = false;
            let mut all_false = true;
            for (k, v) in &self.params {
                if k.eq_ignore_ascii_case(key) {
                    seen = true;
                    if !v.eq_ignore_ascii_case("false") {
                        all_false = false;
                    }
                }
            }
            seen.then_some(!all_false)
        };
        eval("tls").or_else(|| eval("ssl")).unwrap_or(self.srv)
    }

    /// Effective authentication database: explicit `authSource`, else non-empty `database`, else
    /// `"admin"`.
    pub fn auth_source(&self) -> &str {
        self.param("authSource")
            .filter(|s| !s.is_empty())
            .or_else(|| (!self.database.is_empty()).then_some(self.database.as_str()))
            .unwrap_or("admin")
    }

    /// Merge options from a DNS TXT record (`k=v&...`) into `self.params`.
    ///
    /// Per the MongoDB Initial DNS Seedlist Discovery spec, only `authSource`, `replicaSet`, and
    /// `loadBalanced` (case-insensitively) are permitted, duplicate keys within the same TXT
    /// record are rejected, and options already present in the URI take precedence.
    pub fn merge_txt_options(&mut self, txt: &str) -> Result<(), MongoUriError> {
        let trimmed = txt.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let mut parsed: Vec<(String, String)> = Vec::new();
        for pair in trimmed.split('&') {
            let Some((raw_k, raw_v)) = pair.split_once('=') else {
                return Err(MongoUriError::TxtMalformed(pair.to_string()));
            };
            let k = decode(raw_k)?;
            let v = decode(raw_v)?;
            if k.is_empty() || v.is_empty() {
                return Err(MongoUriError::TxtMalformed(pair.to_string()));
            }
            if !ALLOWED_TXT_OPTIONS.iter().any(|allowed| k.eq_ignore_ascii_case(allowed)) {
                return Err(MongoUriError::TxtOptionNotAllowed(k));
            }
            if parsed.iter().any(|(prev, _)| prev.eq_ignore_ascii_case(&k)) {
                return Err(MongoUriError::TxtMalformed(pair.to_string()));
            }
            parsed.push((k, v));
        }
        for (k, v) in parsed {
            if self.param(&k).is_none() {
                self.params.push((k, v));
            }
        }
        Ok(())
    }
}

/// Validate that an SRV record `target` belongs to the parent domain of `srv_host`
/// (case-insensitive, stripping a single trailing DNS dot on `target`), per the MongoDB Initial
/// DNS Seedlist Discovery specification. Rejects whitespace, leading/trailing extra dots, and
/// empty labels in `target`.
pub fn validate_srv_target(srv_host: &str, target: &str) -> Result<(), MongoUriError> {
    validate_srv_host(srv_host)?;
    let mismatch = || MongoUriError::SrvTargetDomainMismatch {
        host: srv_host.to_string(),
        target: target.to_string(),
    };
    let target_clean = target.strip_suffix('.').unwrap_or(target);
    if validate_srv_host(target_clean).is_err() {
        return Err(mismatch());
    }
    let parent = srv_host.split_once('.').map(|(_, p)| p).unwrap_or_default();
    let target_lower = target_clean.to_ascii_lowercase();
    let suffix = format!(".{}", parent.to_ascii_lowercase());
    let valid = target_lower
        .strip_suffix(&suffix)
        .is_some_and(|prefix| !prefix.is_empty() && !prefix.ends_with('.'));
    if valid { Ok(()) } else { Err(mismatch()) }
}

/// Validate that `host` is a well-formed `mongodb+srv://` hostname (at least 3 dot-separated
/// non-empty labels, no trailing dot, no whitespace).
pub fn validate_srv_host(host: &str) -> Result<(), MongoUriError> {
    if host.is_empty() || host.ends_with('.') || host.contains(char::is_whitespace) {
        return Err(MongoUriError::SrvInvalidHost(host.to_string()));
    }
    let mut count = 0usize;
    for label in host.split('.') {
        if label.is_empty() {
            return Err(MongoUriError::SrvInvalidHost(host.to_string()));
        }
        count += 1;
    }
    if count < 3 {
        return Err(MongoUriError::SrvInvalidHost(host.to_string()));
    }
    Ok(())
}

/// Parse a `mongodb://` or `mongodb+srv://` connection URI.
pub fn parse(input: &str) -> Result<MongoUri, MongoUriError> {
    let s = input.trim();
    let (rest, srv) = if let Some(r) = strip_prefix_ci(s, "mongodb+srv://") {
        (r, true)
    } else if let Some(r) = strip_prefix_ci(s, "mongodb://") {
        (r, false)
    } else {
        return Err(MongoUriError::Scheme);
    };

    let (main, query) = match rest.split_once('?') {
        Some((m, q)) => (m, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match main.find('/') {
        Some(i) => (&main[..i], &main[i + 1..]),
        None => (main, ""),
    };
    let (userinfo, hostlist) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let mut uri = MongoUri { srv, ..MongoUri::default() };
    if let Some(u) = userinfo {
        match u.split_once(':') {
            Some((user, pw)) => {
                uri.user = decode(user)?;
                uri.password = Some(decode(pw)?);
            }
            None => uri.user = decode(u)?,
        }
    }

    if hostlist.is_empty() {
        return Err(MongoUriError::Host(String::new()));
    }
    for entry in hostlist.split(',') {
        uri.hosts.push(parse_host(entry)?);
    }

    if srv {
        if uri.hosts.len() > 1 {
            return Err(MongoUriError::SrvMultipleHosts);
        }
        if uri.hosts[0].port.is_some() {
            return Err(MongoUriError::SrvPortNotAllowed);
        }
        validate_srv_host(&uri.hosts[0].host)?;
    }

    uri.database = decode(path)?;
    if let Some(q) = query {
        for pair in q.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            uri.params.push((decode(k)?, decode(v)?));
        }
    }
    Ok(uri)
}

fn parse_host(entry: &str) -> Result<MongoHost, MongoUriError> {
    if entry.is_empty() {
        return Err(MongoUriError::Host(String::new()));
    }
    if let Some(v6) = entry.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or_else(|| MongoUriError::Host(entry.to_string()))?;
        if h.is_empty() {
            return Err(MongoUriError::Host(entry.to_string()));
        }
        let port = if let Some(p) = after.strip_prefix(':') {
            parse_port(p)?
        } else if after.is_empty() {
            None
        } else {
            return Err(MongoUriError::Host(entry.to_string()));
        };
        Ok(MongoHost { host: h.to_string(), port })
    } else {
        let (h, p) = match entry.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (entry, None),
        };
        if h.is_empty() || h.contains(['[', ']']) || p.is_some_and(|p| p.contains(':')) {
            return Err(MongoUriError::Host(entry.to_string()));
        }
        let host = decode(h)?;
        let port = match p {
            Some(p) => parse_port(p)?,
            None => None,
        };
        Ok(MongoHost { host, port })
    }
}

fn parse_port(p: &str) -> Result<Option<u16>, MongoUriError> {
    if p.is_empty() {
        return Err(MongoUriError::Port(String::new()));
    }
    match p.parse::<u16>() {
        Ok(n) if n > 0 => Ok(Some(n)),
        _ => Err(MongoUriError::Port(p.to_string())),
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) && s[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &s[prefix.len()..])
}

fn decode(s: &str) -> Result<String, MongoUriError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3).ok_or(MongoUriError::Encoding)?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| MongoUriError::Encoding)?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| MongoUriError::Encoding)
}

#[cfg(test)]
mod tests;
