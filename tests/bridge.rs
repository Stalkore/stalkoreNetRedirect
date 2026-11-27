//! Routing, keep-alive and reconnection, against a local listener standing in
//! for OpenKore and a fake game that records what reached it.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use stalkore_net_redirect::bridge::{Bridge, GameClient};
use stalkore_net_redirect::frame::{encode, Frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::timeout;

fn frame(kind: u8, payload: &[u8]) -> Frame {
    Frame {
        kind,
        payload: payload.to_vec(),
    }
}

/// Records `S` for what went to the server, `R` for what went to the client and `D` for
/// a disconnect.
struct FakeGame(UnboundedSender<Frame>);

impl GameClient for FakeGame {
    fn send_to_server(&mut self, payload: &[u8]) {
        let _ = self.0.send(frame(b'S', payload));
    }
    fn deliver_to_client(&mut self, payload: &[u8]) {
        let _ = self.0.send(frame(b'R', payload));
    }
    fn disconnect(&mut self) {
        let _ = self.0.send(frame(b'D', &[]));
    }
}

/// The hook's sender, what reached the game, and the running bridge.
fn start(
    bridge: Bridge,
) -> (
    UnboundedSender<Frame>,
    UnboundedReceiver<Frame>,
    JoinHandle<()>,
) {
    let (hook, captured) = unbounded_channel();
    let (seen, game) = unbounded_channel();
    let task = tokio::spawn(async move { bridge.run(captured, FakeGame(seen)).await });
    (hook, game, task)
}

fn fast(kore: SocketAddr) -> Bridge {
    Bridge {
        retry_every: Duration::from_millis(20),
        ..Bridge::new(kore.to_string())
    }
}

async fn within<T>(fut: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(1), fut)
        .await
        .expect("timed out")
}

/// Accepts the bridge and waits until it relays, so captured traffic is
/// forwarded from here on instead of passed through.
async fn accept(listener: &TcpListener, game: &mut UnboundedReceiver<Frame>) -> TcpStream {
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    kore.write_all(&encode(b'R', b"sync")).await.unwrap();
    assert_eq!(within(game.recv()).await, Some(frame(b'R', b"sync")));
    kore
}

async fn read_frame(kore: &mut TcpStream) -> Frame {
    let mut header = [0u8; 3];
    within(kore.read_exact(&mut header)).await.unwrap();
    let mut payload = vec![0u8; u16::from_le_bytes([header[1], header[2]]) as usize];
    within(kore.read_exact(&mut payload)).await.unwrap();
    Frame {
        kind: header[0],
        payload,
    }
}

async fn closed_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
}

#[tokio::test]
async fn captured_traffic_goes_to_kore_as_frames() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(fast(listener.local_addr().unwrap()));
    let mut kore = accept(&listener, &mut game).await;

    hook.send(frame(b'S', &[1, 2])).unwrap();
    hook.send(frame(b'R', &[3])).unwrap();

    assert_eq!(read_frame(&mut kore).await, frame(b'S', &[1, 2]));
    assert_eq!(read_frame(&mut kore).await, frame(b'R', &[3]));
}

#[tokio::test]
async fn kore_frames_reach_the_game_and_keep_alives_do_not() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_hook, mut game, _task) = start(fast(listener.local_addr().unwrap()));
    let mut kore = accept(&listener, &mut game).await;

    let mut wire = encode(b'S', &[1]);
    wire.extend(encode(b'K', &[]));
    wire.extend(encode(b'X', &[9]));
    wire.extend(encode(b'R', &[2]));
    kore.write_all(&wire).await.unwrap();

    assert_eq!(within(game.recv()).await, Some(frame(b'S', &[1])));
    assert_eq!(within(game.recv()).await, Some(frame(b'R', &[2])));
}

#[tokio::test]
async fn a_disconnect_from_kore_ends_the_game_connection_after_what_came_before() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_hook, mut game, _task) = start(fast(listener.local_addr().unwrap()));
    let mut kore = accept(&listener, &mut game).await;

    let mut wire = encode(b'S', &[7]);
    wire.extend(encode(b'D', &[]));
    kore.write_all(&wire).await.unwrap();

    assert_eq!(within(game.recv()).await, Some(frame(b'S', &[7])));
    assert_eq!(within(game.recv()).await, Some(frame(b'D', &[])));
}

#[tokio::test]
async fn without_kore_captured_traffic_passes_straight_through() {
    let (hook, mut game, _task) = start(fast(closed_port().await));

    hook.send(frame(b'S', &[1])).unwrap();
    hook.send(frame(b'R', &[2])).unwrap();

    // `within` is shorter than a refused connect on Windows, so this also
    // fails if pass-through stalls behind a connection attempt.
    assert_eq!(within(game.recv()).await, Some(frame(b'S', &[1])));
    assert_eq!(within(game.recv()).await, Some(frame(b'R', &[2])));
}

#[tokio::test]
async fn direct_initial_login_waits_briefly_for_late_openkore() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    let (hook, mut game, _task) = start(Bridge {
        retry_every: Duration::from_secs(2),
        ..Bridge::new(address.to_string())
    });
    hook.send(frame(b'S', b"login")).unwrap();
    assert!(
        timeout(Duration::from_millis(80), game.recv())
            .await
            .is_err(),
        "initial login bypassed OpenKore before the grace period"
    );
    let listener = socket.listen(4).unwrap();
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', b"login"));
    assert!(timeout(Duration::from_millis(50), game.recv())
        .await
        .is_err());
}

#[tokio::test]
async fn direct_initial_grace_falls_back_in_order_if_openkore_stays_offline() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    let (hook, mut game, _task) = start(fast(address));
    hook.send(frame(b'S', b"first")).unwrap();
    hook.send(frame(b'S', b"second")).unwrap();
    assert!(timeout(Duration::from_millis(100), game.recv())
        .await
        .is_err());
    assert_eq!(within(game.recv()).await, Some(frame(b'S', b"first")));
    assert_eq!(within(game.recv()).await, Some(frame(b'S', b"second")));
}

#[tokio::test]
async fn a_dropped_kore_is_reconnected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(fast(listener.local_addr().unwrap()));
    drop(accept(&listener, &mut game).await);

    let mut kore = accept(&listener, &mut game).await;
    hook.send(frame(b'S', &[1])).unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', &[1]));
}

#[tokio::test]
async fn kore_is_pinged_while_connected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge = Bridge {
        ping_every: Duration::from_millis(50),
        ..fast(listener.local_addr().unwrap())
    };
    let (_hook, mut game, _task) = start(bridge);
    let mut kore = accept(&listener, &mut game).await;

    assert_eq!(read_frame(&mut kore).await, frame(b'K', &[]));
}

#[tokio::test]
async fn a_silent_kore_is_dropped_and_reconnected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge = Bridge {
        silence_limit: Duration::from_millis(100),
        ..fast(listener.local_addr().unwrap())
    };
    let (_hook, mut game, _task) = start(bridge);
    let mut silent = accept(&listener, &mut game).await;

    let mut byte = [0u8; 1];
    assert_eq!(within(silent.read(&mut byte)).await.unwrap(), 0);
    accept(&listener, &mut game).await;
}

#[tokio::test]
async fn an_oversized_payload_is_split_across_frames() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(fast(listener.local_addr().unwrap()));
    let mut kore = accept(&listener, &mut game).await;

    let stream: Vec<u8> = (0..70_000u32).map(|i| i as u8).collect();
    hook.send(frame(b'R', &stream)).unwrap();

    let first = read_frame(&mut kore).await;
    let second = read_frame(&mut kore).await;
    assert_eq!(first.payload.len(), u16::MAX as usize);
    assert_eq!([first.payload, second.payload].concat(), stream);
    assert_eq!(second.kind, b'R');
}

#[tokio::test]
async fn a_kore_that_stops_reading_is_dropped_and_traffic_reaches_the_game() {
    // A small receive window makes the forward block after a few frames.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(4).unwrap();
    let (hook, mut game, _task) = start(Bridge {
        send_stall_limit: Duration::from_millis(200),
        ..fast(listener.local_addr().unwrap())
    });
    let _stalled = accept(&listener, &mut game).await;

    let chunk = vec![7u8; u16::MAX as usize];
    for _ in 0..256 {
        hook.send(frame(b'R', &chunk)).unwrap();
    }
    let direct = timeout(Duration::from_secs(5), game.recv())
        .await
        .expect("a stalled OpenKore held the game's traffic")
        .unwrap();
    assert_eq!(direct, frame(b'R', &chunk));
    within(listener.accept()).await.unwrap();
}

fn settings_folder(test: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("korebridge-bridge-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn with_settings(listener: &TcpListener, dir: &std::path::Path) -> Bridge {
    Bridge {
        settings: Some(dir.to_path_buf()),
        settings_poll: Duration::from_millis(20),
        ..fast(listener.local_addr().unwrap())
    }
}

#[tokio::test]
async fn a_kore_that_stops_reading_settings_is_dropped_and_traffic_reaches_the_game() {
    let dir = settings_folder("stall");
    let file = vec![b'#'; 60_000];
    for index in 0..256 {
        std::fs::write(dir.join(format!("file{index}.txt")), &file).unwrap();
    }
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(4).unwrap();
    let (hook, mut game, _task) = start(Bridge {
        send_stall_limit: Duration::from_millis(200),
        ..with_settings(&listener, &dir)
    });
    let _stalled = within(listener.accept()).await.unwrap();

    hook.send(frame(b'R', b"after")).unwrap();
    let direct = timeout(Duration::from_secs(5), game.recv())
        .await
        .expect("settings held the game's traffic")
        .unwrap();
    assert_eq!(direct, frame(b'R', b"after"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn settings_reach_kore_when_it_connects_and_again_when_changed() {
    let dir = settings_folder("push");
    std::fs::write(dir.join("config.txt"), "attackAuto 2\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_hook, mut game, _task) = start(with_settings(&listener, &dir));
    let mut kore = accept(&listener, &mut game).await;

    assert_eq!(
        read_frame(&mut kore).await,
        frame(b'C', b"config.txt\nattackAuto 2\n")
    );
    std::fs::write(dir.join("mon_control.txt"), "Creamy 0 0 0\n").unwrap();
    assert_eq!(
        read_frame(&mut kore).await,
        frame(b'C', b"mon_control.txt\nCreamy 0 0 0\n")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn settings_kore_changes_are_kept_beside_the_game() {
    let dir = settings_folder("keep");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_hook, mut game, _task) = start(with_settings(&listener, &dir));
    let mut kore = accept(&listener, &mut game).await;

    kore.write_all(&encode(b'C', b"mon_control.txt\nPoring 0 0 0\n"))
        .await
        .unwrap();
    let path = dir.join("mon_control.txt");
    within(async {
        while std::fs::read(&path).ok().as_deref() != Some(&b"Poring 0 0 0\n"[..]) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Not echoed back: the next frame is the keep-alive, not this file.
    assert!(
        timeout(Duration::from_millis(100), read_frame(&mut kore))
            .await
            .is_err(),
        "a file from OpenKore was sent back to it"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn character_settings_negotiate_without_sending_the_old_account_config() {
    let dir = settings_folder("character-negotiate");
    std::fs::write(dir.join("korebridge-profile-mode.txt"), "version 1\n").unwrap();
    std::fs::write(dir.join("config.txt"), "lockMap old_character_map\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(with_settings(&listener, &dir));
    let mut kore = accept(&listener, &mut game).await;
    assert_eq!(read_frame(&mut kore).await, frame(b'C', b"KBSET1\nhello\n"));
    kore.write_all(&encode(b'C', b"KBSET1\nselect\tfirst\t0\t42\n"))
        .await
        .unwrap();
    assert_eq!(
        read_frame(&mut kore).await,
        frame(b'C', b"KBSET1\ninventory\tfirst\n")
    );
    hook.send(frame(b'S', b"the game keeps communicating"))
        .unwrap();
    assert_eq!(
        read_frame(&mut kore).await,
        frame(b'S', b"the game keeps communicating")
    );
    assert_eq!(
        std::fs::read(dir.join("config.txt")).unwrap(),
        b"lockMap old_character_map\n"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn settings_make_progress_while_game_packets_are_already_queued() {
    let dir = settings_folder("character-busy");
    std::fs::write(dir.join("korebridge-profile-mode.txt"), "version 1\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, _game, task) = start(with_settings(&listener, &dir));
    for _ in 0..10000 {
        hook.send(frame(b'S', b"game packet")).unwrap();
    }
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    let mut before = 0;
    loop {
        let next = read_frame(&mut kore).await;
        if next.kind == b'C' {
            assert_eq!(next.payload, b"KBSET1\nhello\n");
            break;
        }
        before += 1;
    }
    task.abort();
    let _ = task.await;
    std::fs::remove_dir_all(dir).unwrap();
    assert!(before < 10000, "settings waited for the whole game backlog");
}

fn named(dispatcher: &TcpListener) -> Bridge {
    Bridge {
        name: Some("alpha".to_owned()),
        negotiate_within: Duration::from_millis(100),
        ..fast(dispatcher.local_addr().unwrap())
    }
}

/// Takes one connection from the bridge and checks it asked for `alpha`.
async fn asked(dispatcher: &TcpListener) -> TcpStream {
    let (mut asked, _) = within(dispatcher.accept()).await.unwrap();
    assert_eq!(read_frame(&mut asked).await, frame(b'N', b"alpha"));
    asked
}

async fn offer(dispatcher: &TcpListener, kore: &TcpListener) {
    let port = kore.local_addr().unwrap().port();
    let mut asked = asked(dispatcher).await;
    asked
        .write_all(&encode(b'P', &port.to_le_bytes()))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_named_bridge_relays_through_the_port_the_dispatcher_offers() {
    let dispatcher = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(named(&dispatcher));

    offer(&dispatcher, &listener).await;
    let mut kore = accept(&listener, &mut game).await;

    hook.send(frame(b'S', &[1])).unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', &[1]));
}

#[tokio::test]
async fn initial_login_waits_for_a_ready_kore_instead_of_bypassing_it() {
    let dispatcher = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(named(&dispatcher));
    hook.send(frame(b'S', b"map login")).unwrap();
    let mut negotiation = asked(&dispatcher).await;
    assert!(
        timeout(Duration::from_millis(25), game.recv())
            .await
            .is_err(),
        "initial login bypassed OpenKore before negotiation completed"
    );
    negotiation
        .write_all(&encode(
            b'P',
            &listener.local_addr().unwrap().port().to_le_bytes(),
        ))
        .await
        .unwrap();
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', b"map login"));
}

#[tokio::test]
async fn a_named_bridge_keeps_trying_a_refusing_kore_instead_of_passing_the_login() {
    let dispatcher = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // A refused connect to localhost takes about two seconds on Windows.
    let bridge = Bridge {
        connect_within: Duration::from_millis(100),
        ..named(&dispatcher)
    };
    let (hook, mut game, _task) = start(bridge);
    hook.send(frame(b'S', b"char login")).unwrap();
    // OpenKore restarting X-Kore: the first port offered refuses.
    let refusing = closed_port().await;
    asked(&dispatcher)
        .await
        .write_all(&encode(b'P', &refusing.port().to_le_bytes()))
        .await
        .unwrap();
    offer(&dispatcher, &listener).await;
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', b"char login"));
    assert!(game.try_recv().is_err(), "the login went past OpenKore");
}

#[tokio::test]
async fn waiting_for_kore_resolves_once_the_offered_port_listens() {
    let dispatcher = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // A refused connect to localhost takes about two seconds on Windows.
    let bridge = Bridge {
        connect_within: Duration::from_millis(100),
        ..named(&dispatcher)
    };
    let waiting = tokio::spawn(async move { bridge.wait_ready(Duration::from_secs(3)).await });

    // The dispatcher answers at once, before the OpenKore it started listens.
    let not_yet = closed_port().await;
    asked(&dispatcher)
        .await
        .write_all(&encode(b'P', &not_yet.port().to_le_bytes()))
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    offer(&dispatcher, &listener).await;
    within(listener.accept()).await.unwrap();
    within(waiting).await.unwrap().unwrap();
}

#[tokio::test]
async fn waiting_for_kore_gives_up_at_the_deadline() {
    let bridge = fast(closed_port().await);
    let waited = within(bridge.wait_ready(Duration::from_millis(100))).await;
    assert_eq!(waited.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn a_dispatcher_that_offers_no_port_is_asked_again() {
    let dispatcher = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, _task) = start(named(&dispatcher));
    hook.send(frame(b'S', &[1])).unwrap();

    drop(asked(&dispatcher).await);
    let _silent = asked(&dispatcher).await;
    offer(&dispatcher, &listener).await;
    // Meanwhile the game's packet waited for the bot's OpenKore instead of passing it.
    let (mut kore, _) = within(listener.accept()).await.unwrap();
    assert_eq!(read_frame(&mut kore).await, frame(b'S', &[1]));
    assert!(game.try_recv().is_err(), "the packet went past OpenKore");
}

#[tokio::test]
async fn the_bridge_stops_once_the_hook_is_gone() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hook, mut game, task) = start(fast(listener.local_addr().unwrap()));
    let _kore = accept(&listener, &mut game).await;

    drop(hook);
    within(task).await.unwrap();
}

#[tokio::test]
async fn the_bridge_stops_once_the_hook_is_gone_even_without_kore() {
    let (hook, _game, task) = start(fast(closed_port().await));

    drop(hook);
    within(task).await.unwrap();
}

static STATUS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[tokio::test]
async fn status_lines_start_with_the_label() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_hook, mut game, _task) = start(Bridge {
        label: "game 7: ".into(),
        status: |line| STATUS.lock().unwrap().push(line.to_owned()),
        ..fast(listener.local_addr().unwrap())
    });
    let _kore = accept(&listener, &mut game).await;
    let lines = STATUS.lock().unwrap().clone();
    assert!(
        lines.contains(&"game 7: connected to OpenKore".to_owned()),
        "{lines:?}"
    );
}
