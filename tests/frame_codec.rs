//! M1 acceptance: the exact wire bytes of the xKore frame codec.
//!
//! These pin the format against the C++ reference, so a change to the byte
//! order or to the consumed count fails here instead of on the wire.

use stalkore_net_redirect::frame::{decode, encode, Frame, HEADER_LEN};

#[test]
fn encode_frame_with_payload() {
    assert_eq!(encode(b'S', &[1, 2]), vec![0x53, 0x02, 0x00, 0x01, 0x02]);
}

#[test]
fn encode_empty_payload() {
    assert_eq!(encode(b'K', &[]), vec![0x4B, 0x00, 0x00]);
}

#[test]
fn decode_full_frame() {
    assert_eq!(
        decode(&[0x53, 0x02, 0x00, 0x01, 0x02]),
        Some((
            Frame {
                kind: b'S',
                payload: vec![1, 2]
            },
            5
        ))
    );
}

#[test]
fn decode_empty_payload() {
    assert_eq!(
        decode(&[0x4B, 0x00, 0x00]),
        Some((
            Frame {
                kind: b'K',
                payload: vec![]
            },
            3
        ))
    );
}

#[test]
fn decode_incomplete_header_is_none() {
    assert_eq!(decode(&[]), None);
    assert_eq!(decode(&[0x53]), None);
    assert_eq!(decode(&[0x53, 0x02]), None);
}

#[test]
fn decode_incomplete_payload_is_none() {
    assert_eq!(decode(&[0x53, 0x02, 0x00]), None);
    assert_eq!(decode(&[0x53, 0x02, 0x00, 0x01]), None);
}

#[test]
fn decode_leaves_trailing_bytes() {
    assert_eq!(
        decode(&[0x53, 0x02, 0x00, 0x01, 0x02, 0xFF]),
        Some((
            Frame {
                kind: b'S',
                payload: vec![1, 2]
            },
            5
        ))
    );
}

#[test]
fn round_trip() {
    let pairs = vec![
        (b'S', vec![1u8, 2]),
        (b'K', vec![]),
        (b'R', vec![0xAAu8; 258]),
    ];
    for (kind, payload) in pairs {
        let wire = encode(kind, &payload);
        assert_eq!(
            decode(&wire),
            Some((
                Frame {
                    kind,
                    payload: payload.clone()
                },
                wire.len()
            ))
        );
        assert_eq!(wire.len(), HEADER_LEN + payload.len());
    }
}
