//! M2 acceptance: the stream reader that turns arbitrary byte chunks into frames.
//!
//! A TCP read hands back whatever happened to arrive: half a frame, three frames,
//! or a frame plus the head of the next one. These pin that a frame surfaces
//! exactly when its last byte lands, and that framing follows the length field
//! alone — an unrecognised kind is still a frame, and still delimited.

use stalkore_net_redirect::frame::{encode, Frame};
use stalkore_net_redirect::reader::FrameReader;

fn frame(kind: u8, payload: &[u8]) -> Frame {
    Frame {
        kind,
        payload: payload.to_vec(),
    }
}

/// Pulls until the reader runs dry.
fn drain(reader: &mut FrameReader) -> Vec<Frame> {
    let mut out = Vec::new();
    while let Some(f) = reader.next_frame() {
        out.push(f);
    }
    out
}

#[test]
fn whole_frame_in_one_chunk() {
    let mut r = FrameReader::new();
    r.feed(&[0x53, 0x02, 0x00, 0x01, 0x02]);
    assert_eq!(drain(&mut r), vec![frame(b'S', &[1, 2])]);
}

#[test]
fn keep_alive_has_an_empty_payload() {
    let mut r = FrameReader::new();
    r.feed(&[0x4B, 0x00, 0x00]);
    assert_eq!(drain(&mut r), vec![frame(b'K', &[])]);
}

#[test]
fn glued_frames_come_out_in_order() {
    let mut r = FrameReader::new();
    r.feed(&[
        0x53, 0x02, 0x00, 0x01, 0x02, 0x4B, 0x00, 0x00, 0x52, 0x01, 0x00, 0xFF,
    ]);
    assert_eq!(
        drain(&mut r),
        vec![frame(b'S', &[1, 2]), frame(b'K', &[]), frame(b'R', &[0xFF]),]
    );
}

#[test]
fn a_frame_split_across_chunks_waits_for_its_last_byte() {
    let mut r = FrameReader::new();
    r.feed(&[0x53, 0x02, 0x00, 0x01]);
    assert_eq!(r.next_frame(), None);
    r.feed(&[0x02]);
    assert_eq!(r.next_frame(), Some(frame(b'S', &[1, 2])));
    assert_eq!(r.next_frame(), None);
}

#[test]
fn a_header_split_across_chunks_is_not_a_frame_yet() {
    let mut r = FrameReader::new();
    for byte in [0x53, 0x02, 0x00] {
        r.feed(&[byte]);
        assert_eq!(r.next_frame(), None, "a header alone is not a frame");
    }
    r.feed(&[0x01, 0x02]);
    assert_eq!(r.next_frame(), Some(frame(b'S', &[1, 2])));
}

#[test]
fn byte_by_byte_yields_the_frame_only_on_its_last_byte() {
    let wire = encode(b'R', b"hello");
    let (last, head) = wire.split_last().expect("encoded frame is never empty");

    let mut r = FrameReader::new();
    for byte in head {
        r.feed(&[*byte]);
        assert_eq!(
            r.next_frame(),
            None,
            "emitted before the frame was complete"
        );
    }
    r.feed(&[*last]);
    assert_eq!(r.next_frame(), Some(frame(b'R', b"hello")));
}

#[test]
fn a_chunk_may_end_in_the_middle_of_the_next_frame() {
    let mut r = FrameReader::new();
    r.feed(&[0x53, 0x02, 0x00, 0x01, 0x02, 0x52, 0x03, 0x00, 0xAA]);
    assert_eq!(r.next_frame(), Some(frame(b'S', &[1, 2])));
    assert_eq!(r.next_frame(), None);

    r.feed(&[0xBB, 0xCC]);
    assert_eq!(r.next_frame(), Some(frame(b'R', &[0xAA, 0xBB, 0xCC])));
}

#[test]
fn a_max_sized_payload_is_reassembled_from_many_chunks() {
    let payload = vec![0xA5u8; u16::MAX as usize];
    let wire = encode(b'R', &payload);

    let mut r = FrameReader::new();
    for chunk in wire.chunks(1024) {
        r.feed(chunk);
    }
    assert_eq!(drain(&mut r), vec![frame(b'R', &payload)]);
    assert_eq!(r.buffered_len(), 0);
}

#[test]
fn an_unknown_kind_is_framed_and_passed_through() {
    let mut r = FrameReader::new();
    r.feed(&[0x58, 0x02, 0x00, 0x01, 0x02]);
    assert_eq!(
        drain(&mut r),
        vec![frame(0x58, &[1, 2])],
        "an unrecognised kind is still a delimited frame; dispatch decides, not framing"
    );
}

#[test]
fn an_unknown_kind_is_consumed_by_its_length_not_scanned_past() {
    // The unknown frame's payload opens with bytes that look exactly like a valid
    // 'S' header. A reader that hunted for something parseable would emit that
    // instead and resynchronise onto the middle of a payload.
    let mut r = FrameReader::new();
    r.feed(&[0x58, 0x04, 0x00, 0x53, 0x02, 0x00, 0xFF, 0x4B, 0x00, 0x00]);
    assert_eq!(
        drain(&mut r),
        vec![frame(0x58, &[0x53, 0x02, 0x00, 0xFF]), frame(b'K', &[]),]
    );
    assert_eq!(r.buffered_len(), 0);
}

#[test]
fn an_unknown_kind_between_valid_frames_does_not_stall_the_stream() {
    let mut r = FrameReader::new();
    r.feed(&[
        0x53, 0x02, 0x00, 0x01, 0x02, 0x58, 0x01, 0x00, 0x99, 0x4B, 0x00, 0x00,
    ]);
    assert_eq!(
        drain(&mut r),
        vec![frame(b'S', &[1, 2]), frame(0x58, &[0x99]), frame(b'K', &[]),]
    );
}

#[test]
fn consumed_bytes_leave_the_buffer() {
    let mut r = FrameReader::new();
    for _ in 0..64 {
        r.feed(&[0x53, 0x02, 0x00, 0x01, 0x02]);
        assert_eq!(r.next_frame(), Some(frame(b'S', &[1, 2])));
        assert_eq!(
            r.buffered_len(),
            0,
            "the reader kept bytes it had already returned"
        );
    }
}

#[test]
fn an_incomplete_frame_stays_buffered() {
    let mut r = FrameReader::new();
    r.feed(&[0x53, 0x02, 0x00, 0x01, 0x02, 0x4B, 0x00]);
    assert_eq!(r.next_frame(), Some(frame(b'S', &[1, 2])));
    assert_eq!(r.next_frame(), None);
    assert_eq!(r.buffered_len(), 2);
}

#[test]
fn an_empty_chunk_is_a_noop() {
    let mut r = FrameReader::new();
    assert_eq!(r.next_frame(), None);
    r.feed(&[]);
    assert_eq!(r.next_frame(), None);
    assert_eq!(r.buffered_len(), 0);
}

#[test]
fn reads_back_a_burst_of_encoded_frames() {
    let sent = vec![
        frame(b'S', b"login"),
        frame(b'K', &[]),
        frame(b'R', &[0u8; 300]),
        frame(b'S', &[0xFF]),
    ];
    let mut wire = Vec::new();
    for f in &sent {
        wire.extend(encode(f.kind, &f.payload));
    }

    let mut r = FrameReader::new();
    for chunk in wire.chunks(7) {
        r.feed(chunk);
    }
    assert_eq!(drain(&mut r), sent);
    assert_eq!(r.buffered_len(), 0);
}
