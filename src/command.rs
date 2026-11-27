//! OpenKore console commands a game sends for its own bot, from its koreBridge button
//! or hotkey. The game opens a local connection to the proxy and writes one line; the
//! proxy knows the game by the process that connected and forwards the line to that
//! game's OpenKore in an `X` frame.
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Exchange one console command on an already connected local socket.
pub fn request(stream: &mut TcpStream, command: &str) -> io::Result<String> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(format!("{command}\n").as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply.trim_end().to_owned())
}

pub const PORT: u16 = 34020;
pub const KIND: u8 = b'X';
/// OpenKore commands are short; anything longer is not one.
pub const MAX_LINE: usize = 512;

pub fn endpoint() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], PORT))
}

/// The command in a line as sent, without its line ending, if it is plain text.
pub fn parse(line: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(line)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    let plain = !text.trim().is_empty() && !text.chars().any(char::is_control);
    (plain && text.len() <= MAX_LINE).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::{parse, MAX_LINE};

    #[test]
    fn console_request_disables_nagle_and_preserves_the_reply() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(line, "kb off\n");
            stream.write_all(b"ok\r\n").unwrap();
        });
        assert_eq!(super::request(&mut client, "kb off").unwrap(), "ok");
        server.join().unwrap();
        assert!(client.nodelay().unwrap());
    }

    #[test]
    fn a_line_is_a_command_only_when_it_is_short_plain_text() {
        assert_eq!(parse(b"kb off\n"), Some("kb off"));
        assert_eq!(parse(b"kb\r\n"), Some("kb"));
        assert_eq!(parse(b"\n"), None);
        assert_eq!(parse(b"kb\x00off\n"), None);
        assert_eq!(parse(&[0xff, b'\n']), None);
        assert_eq!(parse("k".repeat(MAX_LINE + 1).as_bytes()), None);
    }
}
