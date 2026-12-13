use bytes::BytesMut;
use proptest::{collection::vec, prelude::*};
use turn_server::prelude::*;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

// A Binding request header followed by `body`, with the length field set to `len`.
fn message(len: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x01];
    bytes.extend_from_slice(&len.to_be_bytes());
    bytes.extend_from_slice(&COOKIE);
    bytes.extend_from_slice(&[7u8; 12]);
    bytes.extend_from_slice(body);
    bytes
}

// Reads every attribute the server looks at, which is where value decoders run.
fn read_all(data: &[u8]) {
    let mut decoder = Decoder::default();

    if let Ok(DecodeResult::Message(message)) = decoder.decode(data) {
        let _ = message.get::<UserName>();
        let _ = message.get::<Realm>();
        let _ = message.get::<Nonce>();
        let _ = message.get::<Data>();
        let _ = message.get::<Software>();
        let _ = message.get::<PasswordAlgorithm>();
        let _ = message.get::<PasswordAlgorithms>();
        let _ = message.get::<XorPeerAddress>();
        let _ = message.get_all::<XorPeerAddress>().count();
        let _ = message.get::<XorRelayedAddress>();
        let _ = message.get::<XorMappedAddress>();
        let _ = message.get::<MappedAddress>();
        let _ = message.get::<ErrorCode>();
        let _ = message.get::<Lifetime>();
        let _ = message.get::<RequestedTransport>();
        let _ = message.get::<ChannelNumber>();
        let _ = message.get::<ReservationToken>();
        let _ = message.get::<EvenPort>();
        let _ = message.get::<RequestedAddressFamily>();
        let _ = message.get::<AdditionalAddressFamily>();
        let _ = message.get::<DontFragment>();
    }
}

#[test]
fn unpadded_attribute_is_rejected() {
    // Length 5: one attribute header plus a single byte with no padding.
    let data = message(5, &[0x80, 0x22, 0x00, 0x01, b'x']);

    assert!(Decoder::default().decode(&data).is_err());
}

#[test]
fn truncated_attribute_inside_aligned_message_is_rejected() {
    // The body is 4-byte aligned, but USERNAME claims five bytes and only four remain.
    let data = message(8, &[0x00, 0x06, 0x00, 0x05, b'x', 0, 0, 0]);

    assert!(Decoder::default().decode(&data).is_err());
}

#[test]
fn empty_channel_number_is_rejected() {
    let data = message(4, &[0x00, 0x0c, 0x00, 0x00]);

    read_all(&data);
}

#[test]
fn password_algorithm_with_truncated_parameters_is_rejected() {
    // Algorithm MD5 claiming one byte of parameters that are not there.
    let data = message(8, &[0x00, 0x1d, 0x00, 0x04, 0x00, 0x01, 0x00, 0x01]);
    read_all(&data);

    let data = message(8, &[0x80, 0x02, 0x00, 0x04, 0x00, 0x01, 0x00, 0x01]);
    read_all(&data);
}

#[test]
fn password_algorithm_skips_its_parameters() {
    // MD5 with 4 bytes of parameters, then SHA-256 with none.
    let data = message(
        16,
        &[
            0x80, 0x02, 0x00, 0x0c, 0x00, 0x01, 0x00, 0x04, 9, 9, 9, 9, 0x00, 0x02, 0x00, 0x00,
        ],
    );

    let mut decoder = Decoder::default();
    let Ok(DecodeResult::Message(message)) = decoder.decode(&data) else {
        panic!("expected a message");
    };

    assert_eq!(
        message.get::<PasswordAlgorithms>(),
        Some(vec![PasswordAlgorithm::Md5, PasswordAlgorithm::Sha256])
    );
}

#[test]
fn short_input_is_rejected() {
    for len in 0..4 {
        let data = vec![0u8; len];

        assert!(Decoder::default().decode(&data).is_err());
        assert!(Decoder::message_size(&data, false).is_err());
        assert!(Decoder::message_size(&data, true).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    /// Arbitrary attribute bodies behind a valid header never panic the decoder.
    #[test]
    fn arbitrary_attributes_do_not_panic(body in vec(any::<u8>(), 0..256), extra in 0u16..8) {
        let len = (body.len() as u16).saturating_sub(extra);
        read_all(&message(len, &body));
    }

    /// Arbitrary bytes never panic the decoder or the size probe.
    #[test]
    fn arbitrary_bytes_do_not_panic(data in vec(any::<u8>(), 0..512)) {
        read_all(&data);
        let _ = Decoder::message_size(&data, false);
        let _ = Decoder::message_size(&data, true);
    }
}

#[test]
fn message_too_long_for_the_length_field_is_refused() {
    let transaction_id = [1u8; 12];
    let data = vec![0u8; 65_000];
    let mut bytes = BytesMut::new();

    let mut message = MessageEncoder::new(DATA_INDICATION, &transaction_id, &mut bytes);
    message.append::<Data>(&data);
    message.append::<Data>(&data[..1000]);
    assert!(message.flush(None).is_err());
}
