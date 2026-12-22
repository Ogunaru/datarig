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
