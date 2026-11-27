//! Wire format and bounded TCP exchanges for the game's native movement handler.
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Send one movement request, preserving the existing bounded reply contract.
pub fn request(stream: &mut TcpStream, x: u16, y: u16) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(&encode_request(x, y))?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    if reply != [1] {
        return Err(io::Error::other("game is not ready for native movement"));
    }
    Ok(())
}

/// Serve one connection; the caller owns dispatch onto the game's UI thread.
pub fn serve(stream: &mut TcpStream, dispatch: impl FnOnce(u16, u16) -> bool) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let limit = Duration::from_secs(2);
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    let mut bytes = [0; 8];
    stream.read_exact(&mut bytes)?;
    let accepted = decode_request(&bytes).is_some_and(|(x, y)| dispatch(x, y));
    stream.write_all(&[u8::from(accepted)])?;
    // Let the proxy close first so the fixed listener port avoids TIME_WAIT.
    let _ = stream.read(&mut [0]);
    Ok(())
}

/// The movement listener of a game started without a port of its own. Each game
/// on a VM gets its own port, since several can share one.
pub const DEFAULT_PORT: u16 = 34013;

pub fn endpoint(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub fn decode_legacy(packet: &[u8]) -> Option<(u16, u16)> {
    if packet.len() != 5 || packet[..2] != [0x5f, 0x03] {
        return None;
    }
    Some((
        (u16::from(packet[2]) << 2) | (u16::from(packet[3]) >> 6),
        ((u16::from(packet[3]) & 0x3f) << 4) | (u16::from(packet[4]) >> 4),
    ))
}

pub fn encode_request(x: u16, y: u16) -> [u8; 8] {
    let mut bytes = *b"KMV1\0\0\0\0";
    bytes[4..6].copy_from_slice(&x.to_le_bytes());
    bytes[6..8].copy_from_slice(&y.to_le_bytes());
    bytes
}

pub fn decode_request(bytes: &[u8; 8]) -> Option<(u16, u16)> {
    if &bytes[..4] != b"KMV1" {
        return None;
    }
    let x = u16::from_le_bytes([bytes[4], bytes[5]]);
    let y = u16::from_le_bytes([bytes[6], bytes[7]]);
    (x <= 1023 && y <= 1023).then_some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn movement_connections_disable_nagle_and_preserve_acknowledgements() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut receiver, _) = listener.accept().unwrap();
        let server = std::thread::spawn(move || {
            serve(&mut receiver, |x, y| {
                assert_eq!((x, y), (175, 94));
                true
            })
            .unwrap();
            assert!(receiver.nodelay().unwrap());
        });
        request(&mut client, 175, 94).unwrap();
        let client_nodelay = client.nodelay().unwrap();
        drop(client);
        server.join().unwrap();
        assert!(client_nodelay);
    }

    #[test]
    fn malformed_requests_never_dispatch_and_native_rejections_reach_the_client() {
        for malformed in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (mut receiver, _) = listener.accept().unwrap();
            let server = std::thread::spawn(move || {
                serve(&mut receiver, |x, y| {
                    assert!(!malformed, "invalid movement reached the dispatcher");
                    assert_eq!((x, y), (175, 94));
                    false
                })
                .unwrap();
            });
            if malformed {
                client.write_all(b"BAD!\0\0\0\0").unwrap();
                let mut reply = [1];
                client.read_exact(&mut reply).unwrap();
                assert_eq!(reply, [0]);
            } else {
                assert!(request(&mut client, 175, 94).is_err());
            }
            drop(client);
            server.join().unwrap();
        }
    }
    #[test]
    fn decodes_openkore_coordinates_and_ignores_encoded_client_packet() {
        assert_eq!(decode_legacy(&[0x5f, 3, 0x2b, 0xc5, 0xe0]), Some((175, 94)));
        assert_eq!(
            decode_legacy(&[0x5f, 3, 0xff, 0xff, 0xf0]),
            Some((1023, 1023))
        );
        assert_eq!(decode_legacy(&[0xff, 0xb, 0x9e, 0xc3, 0x90, 0x82]), None);
        assert_eq!(decode_legacy(&[0x5f, 3, 0, 0]), None);
    }
    #[test]
    fn local_request_rejects_wrong_protocol_and_out_of_range_coordinates() {
        assert_eq!(decode_request(&encode_request(175, 94)), Some((175, 94)));
        assert_eq!(decode_request(&encode_request(1024, 94)), None);
        assert_eq!(decode_request(b"BAD!\0\0\0\0"), None);
    }
}
