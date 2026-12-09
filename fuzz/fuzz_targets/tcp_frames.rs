#![no_main]

use libfuzzer_sys::fuzz_target;
use turn_server::prelude::*;

// The longest frame the 16-bit length field allows: a STUN header and a full body.
const MAX_FRAME: usize = 20 + u16::MAX as usize;

// Splits a TCP byte stream into frames the way the connection reader does: a frame size is
// always sane, so the reader makes progress and never waits for more than one frame.
fuzz_target!(|data: &[u8]| {
    let mut rest = data;

    while rest.len() >= 4 {
        let Ok(size) = Decoder::message_size(&rest[..4], true) else {
            return;
        };

        assert!((4..=MAX_FRAME).contains(&size), "frame size {size}");

        if size > rest.len() {
            return;
        }

        let _ = Decoder::default().decode(&rest[..size]);

        rest = &rest[size..];
    }
});
