use super::*;

/// RFC 7677 Section 3 official SCRAM-SHA-256 test vector.
#[test]
fn rfc_7677_scram_sha256_vector() {
    let client_nonce = "rOprNGfwEbeRWgbNEkqO".to_string();
    let (mut client, client_first) = ScramClient::with_nonce("user", "pencil", client_nonce).expect("init");
    assert_eq!(client_first, "n,,n=user,r=rOprNGfwEbeRWgbNEkqO");

    let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    let client_final = client.process_server_first(server_first).expect("server-first");
    assert_eq!(
        client_final,
        "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
    );

    let server_final = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";
    client.verify_server_final(server_final).expect("server-final valid");
}

#[test]
fn rejects_bad_server_signature() {
    let client_nonce = "rOprNGfwEbeRWgbNEkqO".to_string();
    let (mut client, _) = ScramClient::with_nonce("user", "pencil", client_nonce).expect("init");
    let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    let _ = client.process_server_first(server_first).expect("server-first");

    let err = client
        .verify_server_final("v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        .expect_err("bad signature must fail");
    assert_eq!(err, ScramError::InvalidServerSignature);
}

#[test]
fn rejects_nul_in_username_or_password() {
    assert_eq!(ScramClient::new("ali\0ce", "pw").err(), Some(ScramError::NullByteInCredential));
    assert_eq!(ScramClient::new("alice", "p\0w").err(), Some(ScramError::NullByteInCredential));
}

#[test]
fn escapes_equals_and_comma_in_username() {
    assert_eq!(escape_username("a=b,c=d"), "a=3Db=2Cc=3Dd");
    let (_, first) = ScramClient::with_nonce("a=b,c", "pw", "NONCE".into()).expect("init");
    assert_eq!(first, "n,,n=a=3Db=2Cc,r=NONCE");
}

#[test]
fn rejects_iterations_below_floor_or_above_cap() {
    let (mut client, _) = ScramClient::with_nonce("user", "pencil", "c_nonce".into()).expect("init");
    let low = client.process_server_first("r=c_nonce_srv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4095");
    assert_eq!(low, Err(ScramError::InvalidIterations(4095)));

    let (mut client2, _) = ScramClient::with_nonce("user", "pencil", "c_nonce".into()).expect("init");
    let high = client2.process_server_first("r=c_nonce_srv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=1000001");
    assert_eq!(high, Err(ScramError::InvalidIterations(1_000_001)));
}

#[test]
fn rejects_server_nonce_not_extending_client_nonce() {
    let (mut client, _) = ScramClient::with_nonce("user", "pencil", "abc".into()).expect("init");
    assert_eq!(
        client.process_server_first("r=xyz,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"),
        Err(ScramError::NonceMismatch)
    );
    assert_eq!(
        client.process_server_first("r=abc,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"),
        Err(ScramError::NonceMismatch)
    );
}
