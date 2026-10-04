use bytes::{BufMut, BytesMut};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use vncserver::encoding::PixelFormat;
use vncserver::rect::Rect;
use vncserver::server::protocol::ClientMessage;

fn corpus() -> Vec<Vec<u8>> {
    let mut format = BytesMut::from(&[0, 0, 0, 0][..]);
    PixelFormat::rgb565().write_to(&mut format);
    let mut encodings = BytesMut::from(&[2, 0, 0, 3][..]);
    encodings.put_i32(16);
    encodings.put_i32(0);
    encodings.put_i32(-223);
    vec![
        format.to_vec(),
        encodings.to_vec(),
        vec![3, 1, 0, 1, 0, 2, 0, 3, 0, 4],
        vec![4, 1, 0, 0, 0, 0, 0, 65],
        vec![5, 1, 0, 2, 0, 3],
        vec![6, 0, 0, 0, 0, 0, 0, 3, b'a', b'b', b'c'],
        vec![150, 1, 0, 1, 0, 2, 0, 3, 0, 4],
    ]
}

#[test]
fn fragmented_messages_preserve_input_until_complete() {
    let expected_region = Rect::new(1, 2, 3, 4);
    let expected_update = ClientMessage::UpdateRequest {
        incremental: true,
        region: expected_region,
    };
    let expected_continuous = ClientMessage::ContinuousUpdates {
        enabled: true,
        region: expected_region,
    };
    let expected_pointer = ClientMessage::Pointer {
        buttons: 1,
        x: 2,
        y: 3,
    };
    let expected = [
        ClientMessage::SetPixelFormat(PixelFormat::rgb565()),
        ClientMessage::SetEncodings(vec![16, 0, -223]),
        expected_update,
        ClientMessage::Key {
            down: true,
            key: 65,
        },
        expected_pointer,
        ClientMessage::CutText("abc".into()),
        expected_continuous,
    ];
    for (wire, expected) in corpus().iter().zip(expected) {
        for split in 0..wire.len() {
            let mut input = BytesMut::from(&wire[..split]);
            assert_eq!(ClientMessage::decode(&mut input).unwrap(), None);
            assert_eq!(input, wire[..split]);
            input.extend_from_slice(&wire[split..]);
            assert_eq!(
                ClientMessage::decode(&mut input).unwrap().as_ref(),
                Some(&expected)
            );
            assert!(input.is_empty());
        }
    }
}

#[test]
fn coalesced_messages_decode_individually() {
    let packets = corpus();
    let mut input: BytesMut = packets.iter().flatten().copied().collect();
    let mut decoded = 0;
    while ClientMessage::decode(&mut input).unwrap().is_some() {
        decoded += 1;
    }
    assert_eq!(decoded, packets.len());
    assert!(input.is_empty());
}

#[test]
fn invalid_pixel_formats_are_rejected_at_protocol_boundary() {
    let cases = [
        ("zero bits", 0, 0),
        ("unsupported 24-bit storage", 0, 24),
        ("zero depth", 1, 0),
        ("excessive depth", 1, 33),
        ("insufficient depth", 1, 23),
        ("invalid byte order", 2, 2),
        ("indexed color", 3, 0),
        ("invalid true-color flag", 3, 2),
        ("zero component", 5, 0),
        ("non-contiguous mask", 5, 250),
        ("component overflow", 10, 31),
        ("overlapping components", 11, 0),
    ];
    for (name, offset, value) in cases {
        let mut wire = BytesMut::from(&[0, 0, 0, 0][..]);
        PixelFormat::rgba32().write_to(&mut wire);
        wire[4 + offset] = value;
        assert!(ClientMessage::decode(&mut wire).is_err(), "{name}");
    }
}

#[test]
fn oversized_clipboard_is_rejected_before_body_arrives() {
    let header = [6, 0, 0, 0, 0xff, 0xff, 0xff, 0xff];
    let mut input = BytesMut::from(&header[..]);
    assert!(ClientMessage::decode(&mut input).is_err());
}

#[test]
fn fuzz_fragmented_and_mutated_protocol_messages() {
    let mut rng = StdRng::seed_from_u64(4);
    let corpus = corpus();
    for case in 0..10_000 {
        let mut packet = corpus[case % corpus.len()].clone();
        let mutations = rng.random_range(1..=packet.len());
        for _ in 0..mutations {
            let index = rng.random_range(0..packet.len());
            packet[index] = rng.random();
        }
        let len = rng.random_range(0..=packet.len());
        let mut input = BytesMut::from(&packet[..len]);
        let original = input.clone();
        match ClientMessage::decode(&mut input) {
            Ok(None) => assert_eq!(input, original),
            Ok(Some(_)) => assert!(input.len() < original.len()),
            Err(_) => {}
        }
    }
}
