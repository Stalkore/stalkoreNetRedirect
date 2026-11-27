//!
//! xKore wire frame: [kind:1][len:u16 little-endian][payload:len]
//!
//! The header is exactly 3 bytes. `len` is the payload size, not the total
//! frame size. `kind` is an ASCII byte: 'R', 'S' or 'K'.

pub const HEADER_LEN: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// Encodes one frame. The returned bytes are ready to put on the wire.
///
/// # Panics
///
/// The length field is two bytes, so a payload longer than `u16::MAX` cannot be
/// expressed. Encoding one panics rather than truncating the length, because a
/// truncated length desynchronises the peer's frame stream.
pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("Payload length exceeds u16 range");
    let mut result = Vec::with_capacity(HEADER_LEN + len as usize);
    result.push(kind);
    result.extend(len.to_le_bytes());
    result.extend(payload);
    result
}

/// Decodes the first frame in `buf`.
///
/// The `usize` is the number of bytes consumed, so a caller holding several
/// frames advances by it and decodes again. A buffer that does not yet hold the
/// whole frame yields `None`, never a partial frame.
///
/// `kind` is returned as read and is never validated here. Framing is driven
/// by the length field alone, so both peers tolerate kinds they do not
/// recognise: OpenKore's `XKore::recv` drops an unknown kind only after
/// framing it, and arkan-relay logs one in a `default` arm. `reader::FrameReader`
/// depends on this: rejecting a kind here would strand a well-formed frame in
/// its buffer and stall every frame queued behind it.
pub fn decode(buf: &[u8]) -> Option<(Frame, usize)> {
    if buf.len() < HEADER_LEN {
        return None;
    }

    let kind = buf[0];
    let len = u16::from_le_bytes([buf[1], buf[2]]) as usize;

    if buf.len() < HEADER_LEN + len {
        return None;
    }

    let payload = buf[HEADER_LEN..HEADER_LEN + len].to_vec();
    Some((Frame { kind, payload }, HEADER_LEN + len))
}
