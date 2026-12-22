use super::*;
use datarig_core::profile::ssh::SshSettings;

fn mongo_cfg(dsn: &str) -> ConnectionConfig {
    ConnectionConfig { driver: "mongodb".into(), dsn: Some(dsn.into()), ..ConnectionConfig::default() }
}

#[test]
fn parses_fields_without_dsn() {
    let cfg = ConnectionConfig {
        driver: "mongodb".into(),
        host: "db.local".into(),
        port: 27018,
        user: "alice".into(),
        password: "secret".into(),
        database: "shop".into(),
        ..ConnectionConfig::default()
    };
    let target = Target::from_config(&cfg, false).expect("valid");
    assert!(!target.srv);
    assert_eq!(target.hosts.len(), 1);
    assert_eq!(target.hosts[0].host, "db.local");
    assert_eq!(target.hosts[0].port, Some(27018));
    assert_eq!(target.user, "alice");
    assert_eq!(target.password.as_deref(), Some("secret"));
    assert_eq!(target.database, "shop");
    assert_eq!(target.auth_source, "shop");
    assert!(!target.direct_connection);
    assert!(!target.load_balanced);
}

#[test]
fn debug_redacts_password() {
    let cfg = mongo_cfg("mongodb://alice:top-secret-pw@127.0.0.1:27017/shop");
    let target = Target::from_config(&cfg, false).expect("valid");
    let dbg = format!("{target:?}");
    assert!(!dbg.contains("top-secret-pw"), "password leaked in Debug: {dbg}");
    assert!(dbg.contains("<redacted>"));
}

#[test]
fn rejects_srv_over_ssh_tunnel() {
    let cfg = mongo_cfg("mongodb+srv://alice:pw@cluster0.example.mongodb.net/shop");
    let err = Target::from_config(&cfg, true).expect_err("srv over dialer must fail");
    assert!(matches!(err, DbError::Settings(_)), "{err:?}");

    let mut cfg_tunnel = cfg.clone();
    cfg_tunnel.tunnel = Some("bastion".into());
    let err = Target::from_config(&cfg_tunnel, false).expect_err("srv over named tunnel must fail");
    assert!(matches!(err, DbError::Settings(_)), "{err:?}");

    let mut cfg_inline = cfg;
    cfg_inline.ssh = Some(SshSettings { enabled: true, ..SshSettings::default() });
    let err = Target::from_config(&cfg_inline, false).expect_err("srv over inline ssh must fail");
    assert!(matches!(err, DbError::Settings(_)), "{err:?}");
}

#[test]
fn enforces_direct_connection_over_ssh_tunnel() {
    let cfg = mongo_cfg("mongodb://alice:pw@mongodb:27017/shop");
    let target = Target::from_config(&cfg, true).expect("valid");
    assert!(target.tunneled);
    assert!(target.direct_connection);
}

#[test]
fn rejects_invalid_load_balanced_combinations() {
    let err = Target::from_config(&mongo_cfg("mongodb://h1:27017/db?loadBalanced=true&replicaSet=rs0"), false)
        .expect_err("loadBalanced + replicaSet");
    assert!(matches!(err, DbError::Settings(_)));

    let err = Target::from_config(&mongo_cfg("mongodb://h1:27017/db?loadBalanced=true&directConnection=true"), false)
        .expect_err("loadBalanced + directConnection");
    assert!(matches!(err, DbError::Settings(_)));

    let err = Target::from_config(&mongo_cfg("mongodb://h1:27017,h2:27017/db?loadBalanced=true"), false)
        .expect_err("loadBalanced + multi-host");
    assert!(matches!(err, DbError::Settings(_)));

    // Valid single-host loadBalanced
    let ok = Target::from_config(&mongo_cfg("mongodb://lb.example.com:27017/db?loadBalanced=true"), false)
        .expect("single-host loadBalanced");
    assert!(ok.load_balanced);
    assert!(!ok.direct_connection);
}

#[test]
fn txt_merge_respects_uri_precedence_and_revalidates() {
    let mut target =
        Target::from_config(&mongo_cfg("mongodb+srv://u:p@cluster0.example.mongodb.net/shop?authSource=custom"), false)
            .expect("valid srv");
    target.apply_txt_options("authSource=admin&replicaSet=atlas-rs0").expect("valid txt merge");
    assert_eq!(target.auth_source, "custom", "URI authSource wins over TXT");
    assert_eq!(target.replica_set.as_deref(), Some("atlas-rs0"));

    // Merging loadBalanced=true when replicaSet is already present must fail validation.
    let mut lb_target =
        Target::from_config(&mongo_cfg("mongodb+srv://u:p@cluster0.example.mongodb.net/shop?replicaSet=rs0"), false)
            .expect("valid srv");
    let err = lb_target.apply_txt_options("loadBalanced=true").expect_err("conflict after TXT merge");
    assert!(matches!(err, DbError::Settings(_)));
}

#[test]
fn rejects_direct_connection_with_srv_or_multi_host() {
    let err = Target::from_config(&mongo_cfg("mongodb+srv://u:p@cluster0.example.mongodb.net/shop?directConnection=true"), false)
        .expect_err("srv + directConnection");
    assert!(matches!(err, DbError::Settings(_)));

    let err = Target::from_config(&mongo_cfg("mongodb://h1:27017,h2:27017/shop?directConnection=true"), false)
        .expect_err("multi-host + directConnection");
    assert!(matches!(err, DbError::Settings(_)));
}
