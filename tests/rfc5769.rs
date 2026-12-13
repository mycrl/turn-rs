//! RFC 5769 test vectors.

use std::net::SocketAddr;

use turn_server::{codec::crypto::hmac_sha256, prelude::*};

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

// The short-term password of sections 2.1-2.3.
const SHORT_TERM_KEY: &[u8] = b"VOkJxbRl1RmTxUk/WvJxBt";

fn request() -> Vec<u8> {
    hex("00 01 00 58 21 12 a4 42 b7 e7 a7 01 bc 34 d6 86 fa 87 df ae
         80 22 00 10 53 54 55 4e 20 74 65 73 74 20 63 6c 69 65 6e 74
         00 24 00 04 6e 00 01 ff 80 29 00 08 93 2f f9 b1 51 26 3b 36
         00 06 00 09 65 76 74 6a 3a 68 36 76 59 20 20 20
         00 08 00 14 9a ea a7 0c bf d8 cb 56 78 1e f2 b5 b2 d3 f2 49 c1 b5 71 a2
         80 28 00 04 e5 7a 3b cf")
}

fn ipv4_response() -> Vec<u8> {
    hex("01 01 00 3c 21 12 a4 42 b7 e7 a7 01 bc 34 d6 86 fa 87 df ae
         80 22 00 0b 74 65 73 74 20 76 65 63 74 6f 72 20
         00 20 00 08 00 01 a1 47 e1 12 a6 43
         00 08 00 14 2b 91 f5 99 fd 9e 90 c3 8c 74 89 f9 2a f9 ba 53 f0 6b e7 d7
         80 28 00 04 c0 7d 4c 96")
}

fn ipv6_response() -> Vec<u8> {
    hex("01 01 00 48 21 12 a4 42 b7 e7 a7 01 bc 34 d6 86 fa 87 df ae
         80 22 00 0b 74 65 73 74 20 76 65 63 74 6f 72 20
         00 20 00 14 00 02 a1 47 01 13 a9 fa a5 d3 f1 79 bc 25 f4 b5 be d2 b9 d9
         00 08 00 14 a3 82 95 4e 4b e6 7b f1 17 84 c9 7c 82 92 c2 75 bf e3 ed 41
         80 28 00 04 c8 fb 0b 4c")
}

fn long_term_request() -> Vec<u8> {
    hex("00 01 00 60 21 12 a4 42 78 ad 34 33 c6 ad 72 c0 29 da 41 2e
         00 06 00 12 e3 83 9e e3 83 88 e3 83 aa e3 83 83 e3 82 af e3 82 b9 00 00
         00 15 00 1c 66 2f 2f 34 39 39 6b 39 35 34 64 36 4f 4c 33 34 6f 4c 39 46 53 54 76 79 36 34 73 41
         00 14 00 0b 65 78 61 6d 70 6c 65 2e 6f 72 67 00
         00 08 00 14 f6 70 24 65 6d d6 4a 3e 02 b8 e0 71 2e 85 c9 a2 8c a8 96 66")
}

// Checks FINGERPRINT and the short-term MESSAGE-INTEGRITY of a sample ending in both.
fn check_integrity(bytes: &[u8]) {
    let mut attributes = Attributes::default();
    let message = Message::decode(bytes, &mut attributes).unwrap();

    assert_eq!(
        message.get::<Fingerprint>(),
        Some(fingerprint(&bytes[..bytes.len() - 8]))
    );

    // The length field covers everything up to the end of MESSAGE-INTEGRITY.
    let integrity = bytes.len() - 8 - 24;
    let mut header = bytes[..4].to_vec();
    header[2..4].copy_from_slice(&((integrity + 24 - 20) as u16).to_be_bytes());

    assert_eq!(
        message.get::<MessageIntegrity>(),
        Some(&hmac_sha1(SHORT_TERM_KEY, &[&header, &bytes[4..integrity]])[..])
    );
}

#[test]
fn sample_request() {
    let bytes = request();
    check_integrity(&bytes);

    let mut attributes = Attributes::default();
    let message = Message::decode(&bytes, &mut attributes).unwrap();

    assert_eq!(message.method(), BINDING_REQUEST);
    assert_eq!(message.get::<Software>(), Some("STUN test client"));
    assert_eq!(message.get::<UserName>(), Some("evtj:h6vY"));
}

#[test]
fn sample_ipv4_response() {
    let bytes = ipv4_response();
    check_integrity(&bytes);

    let mut attributes = Attributes::default();
    let message = Message::decode(&bytes, &mut attributes).unwrap();

    assert_eq!(message.method(), BINDING_RESPONSE);
    assert_eq!(
        message.get::<XorMappedAddress>(),
        Some("192.0.2.1:32853".parse::<SocketAddr>().unwrap())
    );
}

#[test]
fn sample_ipv6_response() {
    let bytes = ipv6_response();
    check_integrity(&bytes);

    let mut attributes = Attributes::default();
    let message = Message::decode(&bytes, &mut attributes).unwrap();

    assert_eq!(
        message.get::<XorMappedAddress>(),
        Some(
            "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
                .parse::<SocketAddr>()
                .unwrap()
        )
    );
}

#[test]
fn sample_long_term_request() {
    let bytes = long_term_request();

    let mut attributes = Attributes::default();
    let message = Message::decode(&bytes, &mut attributes).unwrap();

    let username = message.get::<UserName>().unwrap();
    assert_eq!(username, "\u{30DE}\u{30C8}\u{30EA}\u{30C3}\u{30AF}\u{30B9}");
    assert_eq!(message.get::<Realm>(), Some("example.org"));

    // "The<SOFT HYPHEN>M<FEMININE ORDINAL>tr<ROMAN NUMERAL NINE>" after SASLprep.
    let password = generate_password(username, "TheMatrIX", "example.org", PasswordAlgorithm::Md5);
    assert!(message.verify(&password).is_ok());
}

// RFC 8489 Appendix B.1.
fn sha256_request() -> Vec<u8> {
    hex("00 01 00 9c 21 12 a4 42 78 ad 34 33 c6 ad 72 c0 29 da 41 2e
         00 1e 00 20 4a 3c f3 8f ef 69 92 bd a9 52 c6 78 04 17 da 0f
         24 81 94 15 56 9e 60 b2 05 c4 6e 41 40 7f 17 04
         00 15 00 29 6f 62 4d 61 74 4a 6f 73 32 41 41 41 43 66 2f 2f
         34 39 39 6b 39 35 34 64 36 4f 4c 33 34 6f 4c 39 46 53 54 76
         79 36 34 73 41 00 00 00
         00 14 00 0b 65 78 61 6d 70 6c 65 2e 6f 72 67 00
         00 1c 00 20 e4 68 6c 8f 0e de b5 90 13 e0 70 90 01 0a 93 ef
         cc bc cc 54 4c 0a 45 d9 f8 30 aa 6d 6f 73 5a 01")
}

// The vector's length field (0x9c) is wrong, but its HMAC was computed with it, so only the
// key and the HMAC are checked here.
#[test]
fn sha256_long_term_integrity() {
    let bytes = sha256_request();
    let key = generate_password(
        "\u{30DE}\u{30C8}\u{30EA}\u{30C3}\u{30AF}\u{30B9}",
        "TheMatrIX",
        "example.org",
        PasswordAlgorithm::Sha256,
    );

    let integrity = bytes.len() - 36;
    assert_eq!(
        hmac_sha256(&key, &[&bytes[..integrity]]),
        bytes[integrity + 4..]
    );
}
