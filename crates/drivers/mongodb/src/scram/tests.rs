use super::*;

/// RFC 7677 Section 3 official SCRAM-SHA-256 test vector.
#[test]
fn rfc_7677_scram_sha256_vector() {
    let client_nonce = "rOprNGfwEbeRWgbNEkqO".to_string();
    let (mut client, client_first) =
        ScramClient::with_nonce(ScramMechanism::Sha256, "user", "pencil", client_nonce).expect("init");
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

/// RFC 1321 Section A.5 official MD5 test vectors plus MongoDB `<user>:mongo:<pw>` digest.
#[test]
fn rfc_1321_md5_vectors() {
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
    assert_eq!(md5_hex(b"abcdefghijklmnopqrstuvwxyz"), "c3fcd3d76192e4007dfb496cca67e13b");
    assert_eq!(
        md5_hex(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
        "d174ab98d277d9f5a5611c2c9f419d9f"
    );
    assert_eq!(
        md5_hex(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
        "57edf4a22be3c955ac49da2e2107b67a"
    );
    assert_eq!(md5_hex(b"user:mongo:pencil"), "1c33006ec1ffd90f9cadcbcc0e118200");
}

/// End-to-end MongoDB SCRAM-SHA-1 vector (MD5(`<user>:mongo:<pw>`) + PBKDF2-HMAC-SHA1).
#[test]
fn mongodb_scram_sha1_roundtrip_and_signature_check() {
    let client_nonce = "fyko+d2lbbFgONRv9qkxdawL".to_string();
    let (mut client, client_first) =
        ScramClient::with_nonce(ScramMechanism::Sha1, "user", "pencil", client_nonce).expect("init");
    assert_eq!(client_first, "n,,n=user,r=fyko+d2lbbFgONRv9qkxdawL");

    let salt_bytes = BASE64.decode(b"QSXCR+Q6sek8bf92").unwrap();
    let server_first = "r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,s=QSXCR+Q6sek8bf92,i=4096";
    let client_final = client.process_server_first(server_first).expect("server-first");

    // Independently compute expected MongoDB SCRAM-SHA-1 proof and server verifier.
    let md5_pw = md5_hex(b"user:mongo:pencil");
    let mut salted = [0u8; 20];
    pbkdf2::derive(PBKDF2_HMAC_SHA1, NonZeroU32::new(4096).unwrap(), &salt_bytes, md5_pw.as_bytes(), &mut salted);
    let client_key = hmac_sha1(&salted, b"Client Key");
    let stored_key = sha1(&client_key);
    let server_key = hmac_sha1(&salted, b"Server Key");
    let auth_msg = format!("n=user,r=fyko+d2lbbFgONRv9qkxdawL,{server_first},c=biws,r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j");
    let client_sig = hmac_sha1(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 20];
    for i in 0..20 {
        proof[i] = client_key[i] ^ client_sig[i];
    }
    let expected_final = format!(
        "c=biws,r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,p={}",
        BASE64.encode(&proof)
    );
    assert_eq!(client_final, expected_final);

    let server_sig = hmac_sha1(&server_key, auth_msg.as_bytes());
    let server_final = format!("v={}", BASE64.encode(&server_sig));
    client.verify_server_final(&server_final).expect("valid SCRAM-SHA-1 server signature");

    let bad = client.verify_server_final("v=AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    assert_eq!(bad, Err(ScramError::InvalidServerSignature));
}

#[test]
fn parses_scram_mechanism_case_insensitively() {
    assert_eq!(ScramMechanism::parse("SCRAM-SHA-256"), Some(ScramMechanism::Sha256));
    assert_eq!(ScramMechanism::parse("scram-sha-256"), Some(ScramMechanism::Sha256));
    assert_eq!(ScramMechanism::parse("SCRAM-SHA-1"), Some(ScramMechanism::Sha1));
    assert_eq!(ScramMechanism::parse("scram-sha-1"), Some(ScramMechanism::Sha1));
    assert_eq!(ScramMechanism::parse("MONGODB-X509"), None);
}

#[test]
fn rejects_bad_server_signature() {
    let client_nonce = "rOprNGfwEbeRWgbNEkqO".to_string();
    let (mut client, _) =
        ScramClient::with_nonce(ScramMechanism::Sha256, "user", "pencil", client_nonce).expect("init");
    let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    let _ = client.process_server_first(server_first).expect("server-first");

    let err = client
        .verify_server_final("v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        .expect_err("bad signature must fail");
    assert_eq!(err, ScramError::InvalidServerSignature);
}

#[test]
fn rejects_nul_in_username_or_password() {
    assert_eq!(ScramClient::new(ScramMechanism::Sha256, "ali\0ce", "pw").err(), Some(ScramError::NullByteInCredential));
    assert_eq!(ScramClient::new(ScramMechanism::Sha256, "alice", "p\0w").err(), Some(ScramError::NullByteInCredential));
    assert_eq!(ScramClient::new(ScramMechanism::Sha1, "ali\0ce", "pw").err(), Some(ScramError::NullByteInCredential));
}

#[test]
fn escapes_equals_and_comma_in_username() {
    assert_eq!(escape_username("a=b,c=d"), "a=3Db=2Cc=3Dd");
    let (_, first) = ScramClient::with_nonce(ScramMechanism::Sha256, "a=b,c", "pw", "NONCE".into()).expect("init");
    assert_eq!(first, "n,,n=a=3Db=2Cc,r=NONCE");
}

#[test]
fn rejects_iterations_below_floor_or_above_cap() {
    let (mut client, _) = ScramClient::with_nonce(ScramMechanism::Sha256, "user", "pencil", "c_nonce".into()).expect("init");
    let low = client.process_server_first("r=c_nonce_srv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4095");
    assert_eq!(low, Err(ScramError::InvalidIterations(4095)));

    let (mut client2, _) = ScramClient::with_nonce(ScramMechanism::Sha256, "user", "pencil", "c_nonce".into()).expect("init");
    let high = client2.process_server_first("r=c_nonce_srv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=1000001");
    assert_eq!(high, Err(ScramError::InvalidIterations(1_000_001)));
}

#[test]
fn rejects_server_nonce_not_extending_client_nonce() {
    let (mut client, _) = ScramClient::with_nonce(ScramMechanism::Sha256, "user", "pencil", "abc".into()).expect("init");
    assert_eq!(
        client.process_server_first("r=xyz,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"),
        Err(ScramError::NonceMismatch)
    );
    assert_eq!(
        client.process_server_first("r=abc,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"),
        Err(ScramError::NonceMismatch)
    );
}
