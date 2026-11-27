//! The TCP link to OpenKore, against a local listener standing in for X-Kore.

use std::io::ErrorKind;
use std::time::Duration;

use stalkore_net_redirect::frame::{encode, Frame};
use stalkore_net_redirect::link::KoreLink;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

fn frame(kind: u8, payload: &[u8]) -> Frame {
    Frame {
        kind,
        payload: payload.to_vec(),
    }
}

/// A connected link plus the socket OpenKore would hold.
async fn pair() -> (KoreLink, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (link, accepted) = tokio::join!(KoreLink::connect(addr), listener.accept());
    (link.unwrap(), accepted.unwrap().0)
}

#[tokio::test]
async fn sends_a_frame_as_wire_bytes() {
    let (mut link, mut kore) = pair().await;
    link.send(b'S', &[1, 2]).await.unwrap();

    let mut wire = [0u8; 5];
    kore.read_exact(&mut wire).await.unwrap();
    assert_eq!(wire, [0x53, 0x02, 0x00, 0x01, 0x02]);
}

#[tokio::test]
async fn frames_glued_in_one_write_come_out_one_per_recv() {
    let (mut link, mut kore) = pair().await;
    let mut wire = encode(b'R', &[1]);
    wire.extend(encode(b'K', &[]));
    kore.write_all(&wire).await.unwrap();

    assert_eq!(link.recv().await.unwrap(), Some(frame(b'R', &[1])));
    // The keep-alive is already buffered. A recv that went to the socket
    // before draining the reader would block here, with OpenKore still open.
    let next = timeout(Duration::from_secs(1), link.recv())
        .await
        .expect("a buffered frame waited on the socket");
    assert_eq!(next.unwrap(), Some(frame(b'K', &[])));
}

#[tokio::test]
async fn a_close_between_frames_ends_the_stream() {
    let (mut link, mut kore) = pair().await;
    kore.write_all(&encode(b'K', &[])).await.unwrap();
    drop(kore);

    assert_eq!(link.recv().await.unwrap(), Some(frame(b'K', &[])));
    assert_eq!(link.recv().await.unwrap(), None);
}

#[tokio::test]
async fn a_close_in_the_middle_of_a_frame_is_an_error() {
    let (mut link, mut kore) = pair().await;
    kore.write_all(&[0x52, 0x05, 0x00, 0xAA]).await.unwrap();
    drop(kore);

    let err = link.recv().await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn a_cancelled_recv_keeps_the_bytes_it_already_read() {
    let (mut link, mut kore) = pair().await;
    let wire = encode(b'S', b"cancel");

    kore.write_all(&wire[..4]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), link.recv())
            .await
            .is_err(),
        "half a frame must not be returned"
    );

    kore.write_all(&wire[4..]).await.unwrap();
    // Losing the first half would leave the reader framing from mid-payload
    // and waiting on a length that never arrives.
    let rest = timeout(Duration::from_secs(1), link.recv())
        .await
        .expect("the bytes read before the cancel were lost");
    assert_eq!(rest.unwrap(), Some(frame(b'S', b"cancel")));
}

#[tokio::test]
async fn an_oversized_payload_is_refused_before_touching_the_wire() {
    let (mut link, mut kore) = pair().await;
    let oversized = vec![0u8; u16::MAX as usize + 1];
    let err = link.send(b'S', &oversized).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    link.send(b'K', &[]).await.unwrap();
    let mut wire = [0u8; 3];
    kore.read_exact(&mut wire).await.unwrap();
    assert_eq!(
        wire,
        [0x4B, 0x00, 0x00],
        "bytes of the refused frame reached OpenKore"
    );
}
