use std::hint::black_box;

use criterion::*;
use turn_server::{codec::crypto::fingerprint, prelude::*};

fn without_fingerprint(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = Decoder::default();
    let has_fingerprint = decoder
        .decode(bytes)
        .ok()
        .and_then(DecodeResult::into_message)
        .is_some_and(|message| message.get::<Fingerprint>().is_some());

    if !has_fingerprint {
        return bytes.to_vec();
    }

    let mut result = bytes[..bytes.len() - 8].to_vec();
    let body = u16::from_be_bytes([result[2], result[3]]) - 8;
    result[2..4].copy_from_slice(&body.to_be_bytes());
    result
}

fn criterion_benchmark(c: &mut Criterion) {
    let mut decoder = Decoder::default();

    #[rustfmt::skip]
    let samples = [
        include_bytes!("../tests/samples/BindingRequest.bin").as_slice(),
        include_bytes!("../tests/samples/BindingResponse.bin").as_slice(),
        include_bytes!("../tests/samples/UnauthorizedAllocateRequest.bin").as_slice(),
        include_bytes!("../tests/samples/UnauthorizedAllocateResponse.bin").as_slice(),
        include_bytes!("../tests/samples/AllocateRequest.bin").as_slice(),
        include_bytes!("../tests/samples/AllocateResponse.bin").as_slice(),
        include_bytes!("../tests/samples/CreatePermissionRequest.bin").as_slice(),
        include_bytes!("../tests/samples/CreatePermissionResponse.bin").as_slice(),
        include_bytes!("../tests/samples/ChannelBindRequest.bin").as_slice(),
        include_bytes!("../tests/samples/ChannelBindResponse.bin").as_slice(),
        include_bytes!("../tests/samples/DataIndication.bin").as_slice(),
        include_bytes!("../tests/samples/SendIndication.bin").as_slice(),
        include_bytes!("../tests/samples/RefreshRequest.bin").as_slice(),
        include_bytes!("../tests/samples/RefreshResponse.bin").as_slice(),
    ];
    let no_fingerprint = samples
        .iter()
        .map(|bytes| without_fingerprint(bytes))
        .collect::<Vec<_>>();
    for (index, bytes) in no_fingerprint.iter().enumerate() {
        decoder
            .decode(bytes)
            .unwrap_or_else(|error| panic!("sample {index} without fingerprint: {error:?}"));
    }

    let mut mixed = samples.into_iter().cycle();
    let mut mixed_no_fingerprint = no_fingerprint.iter().map(Vec::as_slice).cycle();

    let mut stun_criterion = c.benchmark_group("stun");

    stun_criterion.bench_function("decode_mixed", |bencher| {
        bencher.iter(|| {
            let sample = mixed.next().unwrap();

            black_box(decoder.decode(black_box(sample)).unwrap());
        })
    });

    stun_criterion.bench_function("decode_no_fingerprint_mixed", |bencher| {
        bencher.iter(|| {
            let sample = mixed_no_fingerprint.next().unwrap();
            black_box(decoder.decode(black_box(sample)).unwrap());
        })
    });

    for (name, sample) in [
        (
            "decode_binding",
            include_bytes!("../tests/samples/BindingRequest.bin").as_slice(),
        ),
        (
            "decode_allocate",
            include_bytes!("../tests/samples/AllocateRequest.bin").as_slice(),
        ),
        (
            "decode_send",
            include_bytes!("../tests/samples/SendIndication.bin").as_slice(),
        ),
    ] {
        stun_criterion.bench_function(name, |bencher| {
            bencher.iter(|| {
                black_box(decoder.decode(black_box(sample)).unwrap());
            })
        });
    }

    let with_fingerprint = include_bytes!("../tests/samples/AllocateResponse.bin");

    stun_criterion.bench_function("decode_fingerprint", |bencher| {
        bencher.iter(|| {
            black_box(
                decoder
                    .decode(black_box(with_fingerprint.as_slice()))
                    .unwrap(),
            );
        })
    });

    let without = without_fingerprint(with_fingerprint);
    stun_criterion.bench_function("decode_fingerprint_removed", |bencher| {
        bencher.iter(|| {
            black_box(decoder.decode(black_box(without.as_slice())).unwrap());
        })
    });

    stun_criterion.bench_function("decode_channel_data", |bencher| {
        let channel_data = include_bytes!("../tests/samples/ChannelData.bin");
        bencher.iter(|| {
            black_box(decoder.decode(black_box(channel_data)).unwrap());
        })
    });

    let allocate_response = include_bytes!("../tests/samples/AllocateResponse.bin");
    stun_criterion.bench_function("fingerprint_crc", |bencher| {
        bencher.iter(|| {
            black_box(fingerprint(black_box(
                &allocate_response[..allocate_response.len() - 8],
            )));
        })
    });

    stun_criterion.finish();
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
