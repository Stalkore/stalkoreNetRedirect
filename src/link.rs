//! TCP link to OpenKore's X-Kore server.
//!
//! OpenKore listens (`localhost:2350` unless `XKore_port` says otherwise) and the
//! bridge connects to it, so this side is always the TCP client.

use std::io::{self, IoSlice};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, ToSocketAddrs};

use crate::frame::Frame;
use crate::reader::FrameReader;

pub struct KoreLink {
    stream: TcpStream,
    reader: FrameReader,
}

impl KoreLink {
    pub async fn connect(addr: impl ToSocketAddrs) -> io::Result<Self> {
        let stream = TcpStream::connect(addr).await?;
        // Game packets are small and latency-bound; Nagle would hold them back
        // waiting for an ACK.
        stream.set_nodelay(true)?;
        Ok(KoreLink {
            stream,
            reader: FrameReader::new(),
        })
    }

    /// Waits for the next whole frame.
    ///
    /// `Ok(None)` means OpenKore closed the connection between frames. Closing
    /// in the middle of a frame is `UnexpectedEof`: the frame is lost, and
    /// treating it as a clean close would hide that.
    ///
    /// Cancel-safe, so it can sit in a `tokio::select!` arm: bytes are only
    /// taken off the socket by a completed read, and they reach the reader
    /// before the next await point.
    pub async fn recv(&mut self) -> io::Result<Option<Frame>> {
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(frame) = self.reader.next_frame() {
                return Ok(Some(frame));
            }
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                if self.reader.buffered_len() == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "OpenKore closed the link in the middle of a frame",
                ));
            }
            self.reader.feed(&chunk[..n]);
        }
    }

    /// Sends one frame.
    ///
    /// The payload comes from the game client, so an oversized one is an error
    /// here rather than the panic `encode` reserves for programming mistakes.
    pub async fn send(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        if payload.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "payload does not fit the frame's u16 length field",
            ));
        }

        // Keep the header and payload as separate slices.  `encode` is still
        // the public wire-format helper, but allocating and copying every
        // frame here needlessly extends the OpenKore decision path.  A
        // vectored write preserves the same byte stream while letting the
        // kernel submit the small header and the packet body together.
        let length = payload.len() as u16;
        let header = [kind, length as u8, (length >> 8) as u8];
        let mut header_offset = 0;
        let mut payload_offset = 0;
        while header_offset < header.len() || payload_offset < payload.len() {
            let written = self
                .stream
                .write_vectored(&[
                    IoSlice::new(&header[header_offset..]),
                    IoSlice::new(&payload[payload_offset..]),
                ])
                .await?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "OpenKore link accepted no frame bytes",
                ));
            }

            let header_remaining = header.len() - header_offset;
            if written < header_remaining {
                header_offset += written;
            } else {
                header_offset = header.len();
                payload_offset += written - header_remaining;
            }
        }
        Ok(())
    }
}
