//!
//! FrameReader is a pure stream accumulator. It is fed arbitrary byte chunks —
//! exactly as a TCP read would hand them back — and pulls whole frames out of
//! what has been fed so far. Framing follows the length field alone; `kind` is
//! never validated here, so an unrecognised kind is a well-delimited frame and
//! passes through unchanged. Parsing is delegated to `frame::decode`; this type
//! owns only the buffering.

use crate::frame::{decode, Frame};

pub struct FrameReader {
    buffer: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        FrameReader { buffer: Vec::new() }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    pub fn next_frame(&mut self) -> Option<Frame> {
        let frame = decode(&self.buffer)?;
        let consumed = frame.1;
        self.buffer.drain(..consumed);
        Some(frame.0)
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}
