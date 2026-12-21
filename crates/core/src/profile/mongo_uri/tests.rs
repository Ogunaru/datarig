use super::*;
use crate::profile::dsn;

#[test]
fn parses_atlas_srv_uri_and_defaults_tls_on() {
    let uri = parse("mongodb+srv://appuser:s%40cr%21et@cluster0.abcde.mongodb.net/shop?retryWrites=true&w=majority")
        .unwrap();
    assert!(uri.srv);
    assert_eq!(uri.user, "appuser");
    assert_eq!(uri.password.as_deref(), Some("s@cr!et"));
    assert_eq!(uri.hosts, vec![MongoHost { host: "cluster0.abcde.mongodb.net".into(), port: None }]);
    assert_eq!(uri.database, "shop");
    assert_eq!(uri.param("retrywrites"), Some("true"));
    assert_eq!(uri.param("W"), Some("majority"));
    assert!(uri.effective_tls());
    assert_eq!(uri.auth_source(), "shop");

    // Case-insensitive scheme and surrounding whitespace.
    let upper = parse("  MONGODB+SRV://cluster0.abcde.mongodb.net  ").unwrap();
    assert!(upper.srv);
    assert_eq!(upper.database, "");
    assert!(upper.effective_tls());
    assert_eq!(upper.auth_source(), "admin");
}

#[test]
fn debug_redacts_password_and_secret_span_masks_srv() {
    let raw = "mongodb+srv://atlas:hunter2@cluster0.abcde.mongodb.net/app?retryWrites=true";
    let parsed = parse(raw).unwrap();
    let dbg = format!("{parsed:?}");
    assert!(!dbg.contains("hunter2"), "{dbg}");
    assert!(dbg.contains("<redacted>"), "{dbg}");

    let (a, b) = dsn::secret_span(raw).unwrap();
    assert_eq!(&raw[a..b], "hunter2");
    assert!(dsn::is_url(raw));
    assert!(dsn::is_url("mongodb://localhost:27017"));
    assert!(dsn::is_url("sqlserver://localhost:1433"));
    assert!(dsn::is_url("mssql://localhost:1433"));

    let empty_pw = parse("mongodb://u:@localhost:27017/db").unwrap();
    assert!(format!("{empty_pw:?}").contains("<unset>"));
    let no_pw = parse("mongodb://u@localhost:27017/db").unwrap();
    assert!(format!("{no_pw:?}").contains("password: None"));

    let key_pw =
        parse("mongodb+srv://cluster0.abcde.mongodb.net/app?TLSCERTIFICATEKEYFILEPASSWORD=topsecret&retryWrites=true")
            .unwrap();
    let dbg_key = format!("{key_pw:?}");
    assert!(!dbg_key.contains("topsecret"), "{dbg_key}");
    assert!(dbg_key.contains("(\"TLSCERTIFICATEKEYFILEPASSWORD\", \"<redacted>\")"), "{dbg_key}");
    assert!(dbg_key.contains("(\"retryWrites\", \"true\")"), "{dbg_key}");

    let empty_key_pw = parse("mongodb://localhost/app?tlsCertificateKeyFilePassword=").unwrap();
    assert!(format!("{empty_key_pw:?}").contains("(\"tlsCertificateKeyFilePassword\", \"<unset>\")"));
}

#[test]
fn effective_tls_and_auth_source_precedence() {
    let srv_off = parse("mongodb+srv://cluster0.abcde.mongodb.net/app?tls=false").unwrap();
    assert!(!srv_off.effective_tls());
    let srv_ssl_off = parse("mongodb+srv://cluster0.abcde.mongodb.net/app?SSL=FALSE").unwrap();
    assert!(!srv_ssl_off.effective_tls());
    // `tls` takes precedence over `ssl`.
    let both = parse("mongodb://db.example:27017/app?ssl=false&tls=true").unwrap();
    assert!(both.effective_tls());
    let tls_false_ssl_true = parse("mongodb://db.example:27017/app?ssl=true&tls=false").unwrap();
    assert!(!tls_false_ssl_true.effective_tls());
    // Invalid or conflicting values fail closed to `true`.
    for raw in [
        "mongodb://db.example:27017/app?tls=yes",
        "mongodb://db.example:27017/app?tls=0",
        "mongodb://db.example:27017/app?tls=invalid&ssl=false",
        "mongodb://db.example:27017/app?tls=true&tls=false",
        "mongodb+srv://cluster0.abcde.mongodb.net/app?tls=invalid",
    ] {
        assert!(parse(raw).unwrap().effective_tls(), "{raw}");
    }

    let plain = parse("mongodb://db.example:27017/app").unwrap();
    assert!(!plain.effective_tls());
    assert_eq!(plain.auth_source(), "app");

    let explicit_auth = parse("mongodb://db.example:27017/app?AUTHSOURCE=admin").unwrap();
    assert_eq!(explicit_auth.auth_source(), "admin");

    let no_db = parse("mongodb://db.example:27017").unwrap();
    assert_eq!(no_db.auth_source(), "admin");
}

#[test]
fn srv_rejects_port_multiple_hosts_and_invalid_hostnames() {
    assert_eq!(
        parse("mongodb+srv://cluster0.abcde.mongodb.net:27017/app"),
        Err(MongoUriError::SrvPortNotAllowed)
    );
    assert_eq!(
        parse("mongodb+srv://a.b.mongodb.net,c.d.mongodb.net/app"),
        Err(MongoUriError::SrvMultipleHosts)
    );
    for bad in [
        "mongodb+srv://localhost/app",
        "mongodb+srv://example.com/app",
        "mongodb+srv://cluster0.abcde.mongodb.net./app",
        "mongodb+srv://.abcde.mongodb.net/app",
        "mongodb+srv://a..b.com/app",
    ] {
        assert!(matches!(parse(bad), Err(MongoUriError::SrvInvalidHost(_))), "{bad}");
    }
}

#[test]
fn validates_srv_target_parent_domain() {
    let host = "cluster0.abcde.mongodb.net";
    assert_eq!(validate_srv_target(host, "cluster0-shard-00-00.abcde.mongodb.net"), Ok(()));
    assert_eq!(validate_srv_target(host, "CLUSTER0-SHARD-00-01.ABCDE.MONGODB.NET."), Ok(()));
    assert_eq!(validate_srv_target(host, "a.b.abcde.mongodb.net."), Ok(()));

    for bad in [
        "abcde.mongodb.net",
        ".abcde.mongodb.net",
        ".a.abcde.mongodb.net",
        "a..b.abcde.mongodb.net",
        "a .abcde.mongodb.net",
        "a.abcde.mongodb.net ",
        "a.abcde.mongodb.net..",
        "evil-abcde.mongodb.net",
        "cluster0.evil.com",
        "cluster0.abcde.mongodb.net.evil.com.",
    ] {
        assert!(
            matches!(validate_srv_target(host, bad), Err(MongoUriError::SrvTargetDomainMismatch { .. })),
            "{bad}"
        );
    }
}

#[test]
fn merges_allowed_txt_options_with_uri_precedence() {
    let mut uri = parse("mongodb+srv://cluster0.abcde.mongodb.net/app?authSource=custom").unwrap();
    uri.merge_txt_options("authSource=admin&replicaSet=atlas-xyz-shard-0&loadBalanced=true").unwrap();
    // URI authSource wins over TXT authSource.
    assert_eq!(uri.param("authSource"), Some("custom"));
    assert_eq!(uri.param("replicaSet"), Some("atlas-xyz-shard-0"));
    assert_eq!(uri.param("loadBalanced"), Some("true"));

    // Case-insensitive allowed keys and empty TXT record.
    let mut uri2 = parse("mongodb+srv://cluster0.abcde.mongodb.net/app").unwrap();
    uri2.merge_txt_options("   ").unwrap();
    uri2.merge_txt_options("AUTHSOURCE=admin&REPLICASET=rs0").unwrap();
    assert_eq!(uri2.auth_source(), "admin");
    assert_eq!(uri2.param("replicaSet"), Some("rs0"));

    // Disallowed options are rejected without partial mutation.
    let mut uri3 = parse("mongodb+srv://cluster0.abcde.mongodb.net/app").unwrap();
    assert_eq!(
        uri3.merge_txt_options("authSource=admin&tls=false"),
        Err(MongoUriError::TxtOptionNotAllowed("tls".into()))
    );
    assert_eq!(uri3.param("authSource"), None);

    // Duplicate keys (case-insensitive) are rejected without partial mutation.
    assert_eq!(
        uri3.merge_txt_options("authSource=admin&replicaSet=a&REPLICASET=b"),
        Err(MongoUriError::TxtMalformed("REPLICASET=b".into()))
    );
    assert_eq!(uri3.param("authSource"), None);
    assert_eq!(uri3.param("replicaSet"), None);

    // Malformed TXT records are rejected.
    for bad in ["authSource", "=admin", "authSource=", "authSource=admin&"] {
        assert!(matches!(uri3.merge_txt_options(bad), Err(MongoUriError::TxtMalformed(_))), "{bad}");
    }
}

#[test]
fn parses_multihost_replica_set_and_ipv6_uris() {
    let uri = parse("mongodb://u:p@rs1.internal:27017,rs2.internal,[::1]:27018/shop?replicaSet=rs0").unwrap();
    assert!(!uri.srv);
    assert_eq!(
        uri.hosts,
        vec![
            MongoHost { host: "rs1.internal".into(), port: Some(27017) },
            MongoHost { host: "rs2.internal".into(), port: None },
            MongoHost { host: "::1".into(), port: Some(27018) },
        ]
    );
    assert_eq!(uri.database, "shop");
    assert_eq!(uri.param("replicaSet"), Some("rs0"));

    assert_eq!(parse("postgres://localhost/db"), Err(MongoUriError::Scheme));
    assert_eq!(parse("mongodb://h:0/db"), Err(MongoUriError::Port("0".into())));
    assert_eq!(parse("mongodb://h:70000/db"), Err(MongoUriError::Port("70000".into())));
    assert_eq!(parse("mongodb://u%zz@h/db"), Err(MongoUriError::Encoding));
    assert!(matches!(parse("mongodb:///db"), Err(MongoUriError::Host(_))));
    assert!(matches!(parse("mongodb://h1,,h2/db"), Err(MongoUriError::Host(_))));
    assert!(matches!(parse("mongodb://[::1/db"), Err(MongoUriError::Host(_))));
    assert!(matches!(parse("mongodb://::1/db"), Err(MongoUriError::Host(_))));
}
