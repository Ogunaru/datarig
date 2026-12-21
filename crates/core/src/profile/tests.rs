use super::*;

#[test]
fn loopback_hosts_are_this_machine() {
    for h in ["localhost", "LOCALHOST", "127.0.0.1", "127.8.9.10", "::1", "[::1]", "::ffff:127.0.0.1"] {
        assert!(is_loopback(h), "{h}");
    }
    for h in ["", "db", "localhost.example", "10.0.0.5", "128.0.0.1", "::2", "0.0.0.0", "my-localhost"] {
        assert!(!is_loopback(h), "{h}");
    }
}

#[test]
fn a_profile_is_exposed_when_it_connects_directly_to_another_machine() {
    let my = ConnectionConfig { driver: "mysql".into(), host: "db.example".into(), ..ConnectionConfig::default() };
    assert!(my.exposed());
    assert!(ConnectionConfig { driver: "mariadb".into(), ..my.clone() }.exposed());
    assert!(ConnectionConfig { driver: "postgres".into(), ..my.clone() }.exposed());
    for host in ["localhost", "127.0.0.1", "::1"] {
        assert!(!ConnectionConfig { host: host.into(), ..my.clone() }.exposed(), "{host}");
    }
    // Through an SSH tunnel: a preset, or the profile's own one while it is on.
    assert!(!ConnectionConfig { tunnel: Some("bastion".into()), ..my.clone() }.exposed());
    let own = ssh::SshSettings { enabled: true, host: "b".into(), user: "u".into(), ..ssh::SshSettings::default() };
    assert!(!ConnectionConfig { ssh: Some(own.clone()), ..my.clone() }.exposed());
    let off = ssh::SshSettings { enabled: false, ..own };
    assert!(ConnectionConfig { ssh: Some(off), ..my.clone() }.exposed());
    // The host of a URL the profile keeps (none: `localhost`).
    let url = |d: &str| ConnectionConfig { dsn: Some(d.into()), host: "127.0.0.1".into(), ..my.clone() };
    assert!(url("mysql://u@db.example/shop?x=1").exposed());
    assert!(!url("mysql://u@127.0.0.1/shop?x=1").exposed());
    assert!(!url("mysql://u@/shop?x=1").exposed());
    // PostgreSQL: a socket directory is this machine; a `key=value` string's hosts (none: the
    // socket) count; a URL with several hosts counts as another machine.
    let pg = ConnectionConfig { driver: "postgres".into(), ..my.clone() };
    assert!(!ConnectionConfig { host: "/var/run/postgresql".into(), ..pg.clone() }.exposed());
    let dsn = |d: &str| ConnectionConfig { dsn: Some(d.into()), ..pg.clone() };
    assert!(!dsn("dbname=app user=me").exposed());
    assert!(!dsn("host=localhost dbname=app").exposed());
    assert!(!dsn("host=/tmp,127.0.0.1 dbname=app").exposed());
    assert!(dsn("host=localhost,db.example dbname=app").exposed());
    assert!(dsn("host=db hostaddr=10.0.0.5").exposed());
    assert!(dsn("postgres://u@h1,h2/db").exposed());
    // MongoDB URLs: local single-host is local; remote, multi-host, and Atlas SRV are exposed.
    assert!(!dsn("mongodb://localhost:27017/app").exposed());
    assert!(!dsn("mongodb://127.0.0.1:27017/app").exposed());
    assert!(!dsn("mongodb://[::1]:27017/app").exposed());
    assert!(dsn("mongodb://db.example:27017/app").exposed());
    assert!(dsn("mongodb://localhost:27017,db.example:27017/app").exposed());
    assert!(dsn("mongodb+srv://cluster0.abcde.mongodb.net/app").exposed());
    assert!(dsn("mongodb://invalid").exposed());
}

#[test]
fn a_profile_is_surely_unencrypted_only_when_exposed_and_its_tls_is_off() {
    let pg = ConnectionConfig { host: "db.example".into(), ..ConnectionConfig::default() };
    // No mode: PostgreSQL's default is off; MySQL's is PREFERRED (it may be encrypted).
    assert!(pg.unencrypted());
    let my = ConnectionConfig { driver: "mysql".into(), ..pg.clone() };
    assert!(!my.unencrypted());
    assert!(ConnectionConfig { sslmode: "DISABLED".into(), ..my.clone() }.unencrypted());
    assert!(!ConnectionConfig { sslmode: "prefer".into(), ..pg.clone() }.unencrypted());
    assert!(!ConnectionConfig { host: "localhost".into(), ..pg.clone() }.unencrypted());
}

#[test]
fn tls_settings_come_from_the_fields_or_a_postgres_dsn() {
    let pg = ConnectionConfig {
        sslmode: "verify-full".into(),
        sslrootcert: Some("/ca.pem".into()),
        ..ConnectionConfig::default()
    };
    let t = pg.tls().unwrap();
    assert_eq!((t.mode, t.ca_file.as_deref()), (TlsMode::VerifyFull, Some("/ca.pem")));
    // A DSN's parameters win over the fields of the same name; the others stay.
    let url = ConnectionConfig {
        dsn: Some("postgres://u@h/db?sslmode=require&sslcert=/c.pem&sslkey=/c.key&application_name=x".into()),
        ..pg.clone()
    };
    let t = url.tls().unwrap();
    // `require` with a CA file (the field's) checks the chain.
    assert_eq!(
        (t.mode, t.ca_file.as_deref(), t.cert_file.as_deref(), t.key_file.as_deref()),
        (TlsMode::VerifyCa, Some("/ca.pem"), Some("/c.pem"), Some("/c.key"))
    );
    let kv = ConnectionConfig { dsn: Some("host=h sslmode=prefer sslrootcert=''".into()), ..pg.clone() };
    let t = kv.tls().unwrap();
    assert_eq!((t.mode, t.ca_file), (TlsMode::Prefer, None));
    let bad = ConnectionConfig { dsn: Some("host=h sslmode=verify".into()), ..pg.clone() };
    assert_eq!(bad.tls(), Err(TlsProblem::UnknownMode("verify".into())));
    // A URL the profile keeps as written (several hosts): its parameters still count.
    let hosts = ConnectionConfig { dsn: Some("postgres://u@h1,h2/db?sslmode=require".into()), ..pg.clone() };
    assert_eq!(hosts.tls().map(|t| t.mode), Ok(TlsMode::VerifyCa), "require, and the field's CA file");
    // Neither form: not readable, never the fields' settings.
    for text in ["postgres://u@h1,h2/db?sslmode=%zz", "host='open"] {
        let c = ConnectionConfig { dsn: Some(text.into()), ..pg.clone() };
        assert_eq!(c.tls(), Err(TlsProblem::DsnUnreadable), "{text}");
    }
    // MySQL's come from its fields; a pinned server key keeps its old default.
    let my = ConnectionConfig { driver: "mysql".into(), ..ConnectionConfig::default() };
    assert_eq!(my.tls().unwrap().mode, TlsMode::Prefer);
    let pinned = ConnectionConfig { server_public_key_file: Some("/k.pem".into()), ..my.clone() };
    assert_eq!(pinned.tls().unwrap().mode, TlsMode::Disable);
}

#[test]
fn a_postgres_url_with_only_tls_parameters_becomes_fields() {
    let mut c = ConnectionConfig {
        dsn: Some("postgres://u@db:6432/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem".into()),
        ..ConnectionConfig::default()
    };
    c.normalize();
    assert_eq!(c.dsn, None);
    assert_eq!((c.host.as_str(), c.port, c.sslmode.as_str()), ("db", 6432, "verify-full"));
    assert_eq!(c.sslrootcert.as_deref(), Some("/etc/ca.pem"));
    assert_eq!(c.display_dsn(), "postgres://u@db:6432/app?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem");
    // Kept as written when something would be lost: another parameter, a repeated one, an
    // unknown mode, or a file the fields already name.
    for (url, field) in [
        ("postgres://h/db?sslmode=require&connect_timeout=3", None),
        ("postgres://h/db?sslcert=/a&sslcert=/b", None),
        ("postgres://h/db?sslmode=verify", None),
        ("postgres://h/db?sslkey=/a", Some("/b")),
    ] {
        let mut c = ConnectionConfig {
            dsn: Some(url.into()),
            sslkey: field.map(str::to_string),
            ..ConnectionConfig::default()
        };
        c.normalize();
        assert_eq!(c.dsn.as_deref(), Some(url));
    }
}

/// A database file is read on this machine: never exposed, whatever host its profile kept; its
/// path is its address in lists.
#[test]
fn a_database_file_is_never_exposed_and_its_path_is_its_address() {
    let c = ConnectionConfig {
        driver: "sqlite".into(),
        host: "db.example".into(),
        sslmode: "disable".into(),
        path: Some("/data/shop.db".into()),
        ..ConnectionConfig::default()
    };
    assert!(c.opens_file());
    assert!(!c.exposed() && !c.unencrypted());
    assert_eq!(c.endpoint(), ("/data/shop.db".into(), String::new(), String::new()));
    assert_eq!(ConnectionConfig { path: None, ..c.clone() }.endpoint().0, "");
    let pg = ConnectionConfig { driver: "postgres".into(), ..c };
    assert!(!pg.opens_file() && pg.exposed());
    assert_eq!(pg.endpoint().0, "db.example:5432");
}
