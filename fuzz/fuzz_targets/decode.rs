#![no_main]

use libfuzzer_sys::fuzz_target;
use turn_server::prelude::*;

// Whatever the bytes are, decoding and reading every attribute must neither panic nor hang.
fuzz_target!(|data: &[u8]| {
    let _ = Decoder::message_size(data, false);
    let _ = Decoder::message_size(data, true);

    let mut decoder = Decoder::default();

    match decoder.decode(data) {
        Ok(DecodeResult::Message(message)) => {
            let _ = message.get::<UserName>();
            let _ = message.get::<UserHash>();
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
            let _ = message.get::<ResponseOrigin>();
            let _ = message.get::<ErrorCode>();
            let _ = message.get::<Lifetime>();
            let _ = message.get::<RequestedTransport>();
            let _ = message.get::<UnknownAttributes>();
            let _ = message.get::<ChannelNumber>();
            let _ = message.get::<ReservationToken>();
            let _ = message.get::<EvenPort>();
            let _ = message.get::<RequestedAddressFamily>();
            let _ = message.get::<AdditionalAddressFamily>();
            let _ = message.get::<DontFragment>();
            let _ = message.get::<Fingerprint>();
            let _ = message.get::<IceControlling>();
            let _ = message.get::<IceControlled>();
            let _ = message.get::<UseCandidate>();
            let _ = message.get::<Priority>();
            let _ = message.unknown_attributes();
            let _ = message.verify(&Password::Md5([0; 16]));
            let _ = message.verify(&Password::Sha256([0; 32]));
        }
        Ok(DecodeResult::ChannelData(_)) | Err(_) => {}
    }
});
