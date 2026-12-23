use super::*;
use datarig_core::profile::ConnectionConfig;

fn target_from(dsn: &str) -> Target {
    let cfg = ConnectionConfig { driver: "mongodb".into(), dsn: Some(dsn.into()), ..ConnectionConfig::default() };
    Target::from_config(&cfg, false).expect("valid target")
}

#[test]
fn parses_ipv4_dns_and_ipv6_host_port() {
    let h1 = parse_host_port("rs-node-1.example.com:27017").unwrap();
    assert_eq!(h1.host, "rs-node-1.example.com");
    assert_eq!(h1.port, Some(27017));

    let h2 = parse_host_port("[::1]:27018").unwrap();
    assert_eq!(h2.host, "::1");
    assert_eq!(h2.port, Some(27018));

    let h3 = parse_host_port("localhost").unwrap();
    assert_eq!(h3.host, "localhost");
    assert_eq!(h3.port, None);
}

#[test]
fn concatenates_single_txt_rr_character_strings() {
    let chunks: Vec<Box<[u8]>> = vec![
        b"authSource=admin".to_vec().into_boxed_slice(),
        b"&replicaSet=atlas-rs0".to_vec().into_boxed_slice(),
    ];
    let joined = join_txt_chunks(&chunks).expect("valid utf8");
    assert_eq!(joined, "authSource=admin&replicaSet=atlas-rs0");
}

#[test]
fn load_balanced_requires_service_id_in_hello() {
    let target = target_from("mongodb://lb.example.com:27017/shop?loadBalanced=true");
    let no_service_id = HelloInfo { is_writable_primary: true, max_wire_version: 25, ..HelloInfo::default() };
    let err = validate_hello_constraints(&target, &no_service_id).expect_err("missing serviceId must fail");
    assert!(matches!(err, DbError::Connection(_)));

    let with_service_id = HelloInfo { has_service_id: true, ..no_service_id };
    validate_hello_constraints(&target, &with_service_id).expect("serviceId present");
}

#[test]
fn replica_set_name_must_match_hello() {
    let target = target_from("mongodb://h1:27017/shop?replicaSet=rs0");
    let mismatch = HelloInfo { set_name: Some("other".into()), ..HelloInfo::default() };
    assert!(validate_hello_constraints(&target, &mismatch).is_err());

    let missing = HelloInfo { set_name: None, ..HelloInfo::default() };
    assert!(validate_hello_constraints(&target, &missing).is_err());

    let matched = HelloInfo { set_name: Some("rs0".into()), ..HelloInfo::default() };
    validate_hello_constraints(&target, &matched).expect("matching setName");
}

#[test]
fn parses_sasl_supported_mechs_from_hello() {
    let doc = doc! {
        "isWritablePrimary": true,
        "maxWireVersion": 21i32,
        "saslSupportedMechs": ["SCRAM-SHA-1", "SCRAM-SHA-256"],
    };
    let info = parse_hello(&doc).expect("parse hello");
    assert_eq!(info.sasl_supported_mechs, vec!["SCRAM-SHA-1", "SCRAM-SHA-256"]);
}

#[test]
fn negotiates_scram_mechanism_per_mongodb_auth_spec() {
    let both = HelloInfo {
        sasl_supported_mechs: vec!["SCRAM-SHA-1".into(), "SCRAM-SHA-256".into()],
        ..HelloInfo::default()
    };
    let sha1_only = HelloInfo { sasl_supported_mechs: vec!["SCRAM-SHA-1".into()], ..HelloInfo::default() };
    let empty = HelloInfo::default();

    assert_eq!(negotiate_scram_mechanism(None, &both), ScramMechanism::Sha256);
    assert_eq!(negotiate_scram_mechanism(None, &sha1_only), ScramMechanism::Sha1);
    assert_eq!(negotiate_scram_mechanism(None, &empty), ScramMechanism::Sha1);

    // Explicit authMechanism always overrides server advertisement.
    assert_eq!(negotiate_scram_mechanism(Some(ScramMechanism::Sha1), &both), ScramMechanism::Sha1);
    assert_eq!(negotiate_scram_mechanism(Some(ScramMechanism::Sha256), &sha1_only), ScramMechanism::Sha256);
}

#[test]
fn clamps_app_name_to_128_utf8_bytes() {
    assert_eq!(clamp_app_name("KorailLive"), "KorailLive");
    let ascii = "a".repeat(200);
    assert_eq!(clamp_app_name(&ascii).len(), 128);
    // 3-byte Hangul characters: 42 * 3 = 126 <= 128, must not split the 43rd char.
    let hangul = "가".repeat(50);
    let clamped = clamp_app_name(&hangul);
    assert_eq!(clamped.len(), 126);
    assert_eq!(clamped.chars().count(), 42);
}
