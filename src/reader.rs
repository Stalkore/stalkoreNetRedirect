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
    /// Bytes before this cursor have already been returned as frames.  Keep
    /// them in place until the consumed prefix is large enough to amortize a
    /// compaction; draining the Vec for every packet copies the whole burst.
    cursor: usize,
}

impl FrameReader {
    pub fn new() -> Self {
        FrameReader {
            buffer: Vec::new(),
            cursor: 0,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if self.cursor == self.buffer.len() {
            self.buffer.clear();
            self.cursor = 0;
        }
        self.buffer.extend_from_slice(chunk);
    }

    pub fn next_frame(&mut self) -> Option<Frame> {
        let frame = decode(&self.buffer[self.cursor..])?;
        self.cursor += frame.1;
        if self.cursor == self.buffer.len() {
            self.buffer.clear();
            self.cursor = 0;
        } else if self.cursor >= 4096 && self.cursor * 2 >= self.buffer.len() {
            self.buffer.drain(..self.cursor);
            self.cursor = 0;
        }
        Some(frame.0)
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len() - self.cursor
    }
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}
