use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bridge::{Bridge, GameClient};
use crate::frame::Frame;
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedSender, WeakUnboundedSender},
    oneshot,
};

use super::ports::{PortMap, Role};

/// Relay behaviour read from koreBridge.ini.
#[derive(Clone, Copy)]
pub struct Settings {
    pub direct_kore: bool,
    pub trace: bool,
    /// Structured byte counts at each relay boundary, without packet contents.
    pub diagnostics: bool,
    /// Explicit comparison path: forward directly, without attaching OpenKore.
    pub passthrough: bool,
    pub native_movement: bool,
    /// How long one side's close waits before reaching the other side, so bytes
    /// read just before it can still make the round trip through OpenKore.
    // ponytail: fixed wait; an OpenKore busier than this cuts the last bytes, track
    // bytes in flight if that shows up.
    pub drain: Duration,
    /// How long a game may send nothing on its map connection before it is ended.
    /// The client syncs about every 12 seconds even when idle, so silence means
    /// its main loop stopped, as when a lost Direct3D device leaves it on a modal
    /// error. Its launcher, when supervising, starts it again.
    pub silence: Option<Duration>,
    pub on_silence: fn(u16, u16),
}

#[derive(Clone, Default)]
pub struct ProxyGame {
    inner: Arc<Mutex<Option<Active>>>,
    generation: Arc<AtomicU64>,
    /// The game process, named in traces so two games on one VM read apart.
    pid: u32,
    trace: bool,
    diagnostics: Option<Observation>,
    /// Moves for the game's native handler, when moves go through it; see `start_mover`.
    mover: Option<mpsc::Sender<(u16, u16)>>,
    drain: Duration,
}

/// The game a connection belongs to, as its launcher recorded it in
/// `clients\<pid>` beside the proxy.
#[derive(Debug, PartialEq)]
struct Client {
    /// The game process; each one keeps its own relay.
    pid: u32,
    name: Option<String>,
    passthrough: bool,
    move_port: u16,
}

impl Client {
    /// A game without a record, such as one started by hand, keeps the proxy's
    /// `--name` and the default movement port: the single-client setup.
    fn of(records: &Path, local_port: u16, remote_port: u16) -> Self {
        let pid = super::owner::owner(local_port, remote_port)
            .ok()
            .flatten()
            .unwrap_or(0);
        let record = fs::read_to_string(records.join(pid.to_string())).unwrap_or_default();
        Self::from_record(pid, &record)
    }

    fn from_record(pid: u32, record: &str) -> Self {
        Self {
            pid,
            name: super::setting(record, "name").map(str::to_owned),
            passthrough: super::setting(record, "passthrough") == Some("1"),
            move_port: super::setting(record, "move_port")
                .and_then(|port| port.parse().ok())
                .unwrap_or(crate::native_move::DEFAULT_PORT),
        }
    }
}

struct Active {
    generation: u64,
    client: TcpStream,
    server: TcpStream,
}

#[derive(Clone)]
struct Observation {
    connection: u64,
    pid: u32,
    port: u16,
}

impl Observation {
    fn emit(&self, boundary: &'static str, length: usize, error: Option<i32>) {
        let code = error.map_or_else(|| "null".to_owned(), |code| code.to_string());
        eprintln!(
            "KORETRANSPORT {{\"event\":\"transport_io\",\"connection\":{},\"pid\":{},\"target_port\":{},\"boundary\":\"{boundary}\",\"length\":{length},\"os_code\":{code}}}",
            self.connection, self.pid, self.port
        );
    }
}

impl ProxyGame {
    fn observe(&self, boundary: &'static str, length: usize, error: Option<i32>) {
        if let Some(observation) = &self.diagnostics {
            observation.emit(boundary, length, error);
        }
    }

    fn activate(&self, client: &TcpStream, server: &TcpStream) -> io::Result<u64> {
        client.set_write_timeout(Some(Duration::from_secs(5)))?;
        server.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut state = lock(&self.inner);
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let active = Active {
            generation,
            client: client.try_clone()?,
            server: server.try_clone()?,
        };
        if let Some(old) = state.replace(active) {
            let _ = old.client.shutdown(Shutdown::Both);
            let _ = old.server.shutdown(Shutdown::Both);
        }
        Ok(generation)
    }

    fn shutdown_after(&self, generation: u64, client_side: bool) {
        let active = self.inner.clone();
        let drain = self.drain;
        thread::spawn(move || {
            thread::sleep(drain);
            let state = lock(&active);
            let Some(state) = state
                .as_ref()
                .filter(|state| state.generation == generation)
            else {
                return;
            };
            let stream = if client_side {
                &state.server
            } else {
                &state.client
            };
            let _ = stream.shutdown(Shutdown::Write);
        });
    }

    fn write(&self, to_server: bool, payload: &[u8]) {
        self.trace(if to_server { "to-server" } else { "to-client" }, payload);
        let mut guard = lock(&self.inner);
        let Some(state) = guard.as_mut() else {
            return;
        };
        let destination = if to_server {
            &mut state.server
        } else {
            &mut state.client
        };
        if let Err(error) = destination.write_all(payload) {
            self.observe(
                if to_server {
                    "server_write_error"
                } else {
                    "client_write_error"
                },
                0,
                error.raw_os_error(),
            );
            eprintln!("connection {} write failed: {error}", state.generation);
            let _ = state.client.shutdown(Shutdown::Both);
            let _ = state.server.shutdown(Shutdown::Both);
            *guard = None;
        } else {
            self.observe(
                if to_server { "to_server" } else { "to_client" },
                payload.len(),
                None,
            );
        }
    }

    fn trace(&self, boundary: &str, payload: &[u8]) {
        if !self.trace {
            return;
        }
        // No payload dump: map login includes session credentials. Fingerprints
        // compare exact bytes while keeping those bytes out of diagnostics.
        let hash = payload.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        let opcode = payload
            .get(..2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        eprintln!(
            "map-trace {millis} {boundary} len={} opcode={opcode:04x?} fnv64={hash:016x} game={}",
            payload.len(),
            self.pid
        );
    }
}

impl GameClient for ProxyGame {
    fn send_to_server(&mut self, payload: &[u8]) {
        if let Some(mover) = &self.mover {
            if let Some(target) = crate::native_move::decode_legacy(payload) {
                // Native client output is 0BFF, so it cannot recurse here.
                let _ = mover.send(target);
                return;
            }
        }
        self.write(true, payload);
    }

    fn deliver_to_client(&mut self, payload: &[u8]) {
        self.write(false, payload);
    }

    /// Both sides at once: the game sees its connection lost, as from a server that went.
    fn disconnect(&mut self) {
        if let Some(state) = lock(&self.inner).as_ref() {
            eprintln!(
                "game {}: OpenKore disconnected it from the server",
                self.pid
            );
            let _ = state.server.shutdown(Shutdown::Both);
            let _ = state.client.shutdown(Shutdown::Both);
        }
    }
}

struct ActiveRelay {
    game: ProxyGame,
    stop: oneshot::Sender<()>,
    /// Where commands for this game's OpenKore enter its session; see `serve_commands`.
    /// Weak: the entry outlives the relay, and a strong sender kept the channel open, so a
    /// dead game's bridge went on reconnecting and held OpenKore from the next login.
    commands: WeakUnboundedSender<Frame>,
}

/// Asks the game for each move on a thread of its own. The game takes a move only on its
/// tick; waited for in the session, it held every packet behind it (2026-11-07: p50
/// 152 ms behind a move, 20 ms without). Only the newest step counts: an older one,
/// sent late, would walk the bot back. The thread ends with the game's last sender.
fn start_mover(endpoint: SocketAddr, pid: u32) -> mpsc::Sender<(u16, u16)> {
    let (sender, moves) = mpsc::channel::<(u16, u16)>();
    thread::spawn(move || {
        while let Ok(mut target) = moves.recv() {
            while let Ok(newer) = moves.try_recv() {
                target = newer;
            }
            let (x, y) = target;
            match request_move(endpoint, x, y) {
                Ok(()) => eprintln!("native-move: dispatched ({x}, {y}) through game {pid}"),
                Err(error) => eprintln!("native-move: blocked ({x}, {y}) in game {pid}: {error}"),
            }
        }
    });
    sender
}

fn request_move(endpoint: SocketAddr, x: u16, y: u16) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&endpoint, Duration::from_millis(250))?;
    crate::native_move::request(&mut stream, x, y)
}

impl ActiveRelay {
    fn stop(self) {
        self.game.observe("relay_stopped", 0, None);
        if let Some(active) = lock(&self.game.inner).take() {
            let _ = active.client.shutdown(Shutdown::Both);
            let _ = active.server.shutdown(Shutdown::Both);
        }
        let _ = self.stop.send(());
    }
}

/// The live relay of each game process: a game's new connection replaces only its own.
// ponytail: an exited game's entry stays until its PID connects again, a few hundred
// bytes per restart; prune on process exit if restarts ever number in the thousands.
type Sessions = Arc<Mutex<HashMap<u32, ActiveRelay>>>;

/// Where the proxy finds who each game is, and each account's OpenKore settings.
#[derive(Clone)]
pub struct Folders {
    /// `clients\<pid>`, written by the launcher.
    pub records: PathBuf,
    /// `<account>\*.txt`, OpenKore's own files, kept in the game folder.
    pub settings: PathBuf,
}

pub fn start_listeners(
    ports: &[PortMap],
    bridge: Bridge,
    settings: Settings,
    folders: Folders,
) -> io::Result<()> {
    let sessions: Sessions = Arc::default();
    for &port in ports {
        let listener = TcpListener::bind(("0.0.0.0", port.proxy))?;
        let bridge = bridge.clone();
        let sessions = sessions.clone();
        let folders = folders.clone();
        thread::spawn(move || listen(listener, port, bridge, sessions, settings, folders));
    }
    match TcpListener::bind(crate::command::endpoint()) {
        Ok(listener) => {
            thread::spawn(move || serve_commands(listener, sessions));
        }
        // The bot still plays; only the game's button and hotkey go unanswered.
        Err(error) => eprintln!("command listener failed: {error}"),
    }
    Ok(())
}

fn listen(
    listener: TcpListener,
    port: PortMap,
    bridge: Bridge,
    sessions: Sessions,
    settings: Settings,
    folders: Folders,
) {
    eprintln!(
        "transparent listener {} -> target port {}",
        port.proxy, port.target
    );
    for accepted in listener.incoming() {
        match accepted {
            Ok(stream) => {
                let bridge = bridge.clone();
                let sessions = sessions.clone();
                let folders = folders.clone();
                thread::spawn(move || {
                    let connected = stream.peer_addr().and_then(|peer| {
                        // After the WinDivert reflection the peer port is the game's own.
                        let client = Client::of(&folders.records, peer.port(), port.target);
                        connect(
                            stream,
                            port,
                            bridge,
                            sessions,
                            settings,
                            client,
                            &folders.settings,
                        )
                    });
                    if let Err(error) = connected {
                        eprintln!("target port {} connection failed: {error}", port.target);
                    }
                });
            }
            Err(error) => eprintln!("listener {} accept failed: {error}", port.proxy),
        }
    }
}

fn connect(
    stream: TcpStream,
    port: PortMap,
    bridge: Bridge,
    sessions: Sessions,
    settings: Settings,
    client: Client,
    settings_root: &Path,
) -> io::Result<()> {
    let peer = stream.peer_addr()?;
    let destination = SocketAddr::new(peer.ip(), port.alternate);
    let server = TcpStream::connect_timeout(&destination, Duration::from_secs(5))?;
    stream.set_nodelay(true)?;
    server.set_nodelay(true)?;
    static CONNECTION: AtomicU64 = AtomicU64::new(1);
    let diagnostics = settings.diagnostics.then(|| Observation {
        connection: CONNECTION.fetch_add(1, Ordering::Relaxed),
        pid: client.pid,
        port: port.target,
    });
    if client.passthrough || settings.passthrough {
        eprintln!(
            "RO manual connection from game {} to port {}",
            client.pid, port.target
        );
        if let Some(observation) = &diagnostics {
            observation.emit("connected", 0, None);
        }
        return relay_manual(stream, server, diagnostics);
    }
    eprintln!(
        "RO connection from game {} to port {}",
        client.pid, port.target
    );
    let name = client.name.or(bridge.name);
    let account_settings = name
        .as_ref()
        .filter(|_| port.role.carries_settings())
        .map(|name| settings_root.join(name));
    let bridge = Bridge {
        name: if settings.direct_kore { None } else { name },
        settings: account_settings,
        label: format!("game {}: ", client.pid),
        ..bridge
    };
    let game = ProxyGame {
        pid: client.pid,
        trace: settings.trace && port.role == Role::Map,
        diagnostics,
        mover: (settings.native_movement && port.role == Role::Map)
            .then(|| start_mover(crate::native_move::endpoint(client.move_port), client.pid)),
        drain: settings.drain,
        ..ProxyGame::default()
    };
    if port.role == Role::Map {
        stream.set_read_timeout(settings.silence)?;
    }
    let generation = game.activate(&stream, &server)?;
    game.observe("connected", 0, None);
    let (captured, receiver) = unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let previous = lock(&sessions).insert(
        client.pid,
        ActiveRelay {
            game: game.clone(),
            stop,
            commands: captured.downgrade(),
        },
    );
    if let Some(previous) = previous {
        previous.stop();
    }
    let relay_game = game.clone();
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("cannot start session runtime");
        runtime.block_on(async move {
            tokio::select! {
                _ = bridge.run(receiver, relay_game) => {},
                _ = stopped => {},
            }
        });
    });

    let client_game = game.clone();
    let client_captured = captured.clone();
    let local_port = peer.port();
    thread::spawn(move || {
        if capture(stream, b'S', client_captured, &client_game, generation) == Ended::Silent {
            (settings.on_silence)(local_port, port.target);
        }
        client_game.shutdown_after(generation, true);
    });

    capture(server, b'R', captured, &game, generation);
    game.shutdown_after(generation, false);
    Ok(())
}

fn relay_manual(
    mut client: TcpStream,
    mut server: TcpStream,
    diagnostics: Option<Observation>,
) -> io::Result<()> {
    client.set_read_timeout(Some(Duration::from_millis(250)))?;
    server.set_read_timeout(Some(Duration::from_millis(250)))?;
    client.set_write_timeout(Some(Duration::from_secs(5)))?;
    server.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut client_reader = client.try_clone()?;
    let mut server_writer = server.try_clone()?;
    let closed = Arc::new(AtomicBool::new(false));
    let sender_closed = closed.clone();
    let sender_diagnostics = diagnostics.clone();
    let forward = thread::spawn(move || {
        manual_copy(
            &mut client_reader,
            &mut server_writer,
            &sender_closed,
            sender_diagnostics.as_ref(),
            true,
        )
    });
    let result = manual_copy(
        &mut server,
        &mut client,
        &closed,
        diagnostics.as_ref(),
        false,
    );
    let _ = forward.join();
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    if let Some(observation) = &diagnostics {
        observation.emit("relay_stopped", 0, None);
    }
    result
}

fn manual_copy(
    source: &mut TcpStream,
    destination: &mut TcpStream,
    closed: &AtomicBool,
    diagnostics: Option<&Observation>,
    from_client: bool,
) -> io::Result<()> {
    let mut bytes = [0; 16384];
    let result = loop {
        if closed.load(Ordering::Relaxed) {
            break Ok(());
        }
        match source.read(&mut bytes) {
            Ok(0) => {
                if let Some(observation) = diagnostics {
                    observation.emit(
                        if from_client {
                            "client_eof"
                        } else {
                            "server_eof"
                        },
                        0,
                        None,
                    );
                }
                break Ok(());
            }
            Ok(n) => {
                if let Some(observation) = diagnostics {
                    observation.emit(
                        if from_client {
                            "from_client"
                        } else {
                            "from_server"
                        },
                        n,
                        None,
                    );
                }
                if let Err(error) = destination.write_all(&bytes[..n]) {
                    if let Some(observation) = diagnostics {
                        observation.emit(
                            if from_client {
                                "server_write_error"
                            } else {
                                "client_write_error"
                            },
                            0,
                            error.raw_os_error(),
                        );
                    }
                    break Err(error);
                }
                if let Some(observation) = diagnostics {
                    observation.emit(
                        if from_client {
                            "to_server"
                        } else {
                            "to_client"
                        },
                        n,
                        None,
                    );
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(error) => {
                if let Some(observation) = diagnostics {
                    observation.emit(
                        if from_client {
                            "client_read_error"
                        } else {
                            "server_read_error"
                        },
                        0,
                        error.raw_os_error(),
                    );
                }
                break Err(error);
            }
        }
    };
    closed.store(true, Ordering::Relaxed);
    result
}

#[derive(Debug, PartialEq)]
enum Ended {
    Closed,
    /// No bytes arrived within the read timeout.
    Silent,
}

fn capture(
    mut source: TcpStream,
    kind: u8,
    captured: UnboundedSender<Frame>,
    game: &ProxyGame,
    generation: u64,
) -> Ended {
    let mut buffer = [0u8; 8192];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => {
                game.observe(
                    if kind == b'S' {
                        "client_eof"
                    } else {
                        "server_eof"
                    },
                    0,
                    None,
                );
                return Ended::Closed;
            }
            Ok(length) => {
                game.observe(
                    if kind == b'S' {
                        "from_client"
                    } else {
                        "from_server"
                    },
                    length,
                    None,
                );
                game.trace(
                    if kind == b'S' {
                        "from-client"
                    } else {
                        "from-server"
                    },
                    &buffer[..length],
                );
                // Serialize admission with activation: an old reader cannot enqueue
                // traffic after a new connection has become active.
                let state = lock(&game.inner);
                if !state
                    .as_ref()
                    .is_some_and(|active| active.generation == generation)
                {
                    return Ended::Closed;
                }
                if captured
                    .send(Frame {
                        kind,
                        payload: buffer[..length].to_vec(),
                    })
                    .is_err()
                {
                    return Ended::Closed;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ended::Silent
            }
            Err(error) => {
                game.observe(
                    if kind == b'S' {
                        "client_read_error"
                    } else {
                        "server_read_error"
                    },
                    0,
                    error.raw_os_error(),
                );
                eprintln!("RO stream read failed: {error}");
                return Ended::Closed;
            }
        }
    }
}

/// Forwards the commands a game sends for its own OpenKore (`crate::command`),
/// answering each connection with `ok` or why it was refused.
fn serve_commands(listener: TcpListener, sessions: Sessions) {
    for stream in listener.incoming().flatten() {
        if let Err(error) = serve_command(stream, &sessions) {
            eprintln!("command connection failed: {error}");
        }
    }
}

fn serve_command(mut stream: TcpStream, sessions: &Sessions) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let reply = match forward_command(&stream, sessions) {
        Ok(()) => "ok".to_owned(),
        Err(error) => {
            eprintln!("command refused: {error}");
            format!("refused: {error}")
        }
    };
    stream.write_all(format!("{reply}\n").as_bytes())
}

fn forward_command(stream: &TcpStream, sessions: &Sessions) -> io::Result<()> {
    use crate::command::{parse, KIND, MAX_LINE};
    // The process at the other end says which game this is; nothing it writes can.
    let pid = super::owner::owner(stream.peer_addr()?.port(), stream.local_addr()?.port())?
        .ok_or_else(|| io::Error::other("unknown process"))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut line = Vec::new();
    io::BufRead::read_until(
        &mut io::BufReader::new(stream.take(MAX_LINE as u64 + 2)),
        b'\n',
        &mut line,
    )?;
    let command = parse(&line)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not a command line"))?;
    let sessions = lock(sessions);
    let relay = sessions
        .get(&pid)
        .ok_or_else(|| io::Error::other(format!("process {pid} has no game session")))?;
    let ended = || io::Error::other(format!("game {pid}'s session has ended"));
    relay
        .commands
        .upgrade()
        .ok_or_else(ended)?
        .send(Frame {
            kind: KIND,
            payload: command.as_bytes().to_vec(),
        })
        .map_err(|_| ended())?;
    eprintln!("game {pid}: command \"{command}\" sent to OpenKore");
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_rejection_also_disables_nagle_on_the_reply_socket() {
        let (server, mut client) = pair();
        let observed = server.try_clone().unwrap();
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let worker = thread::spawn(move || serve_command(server, &sessions).unwrap());
        client.write_all(b"kb off\n").unwrap();
        let mut reply = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&client), &mut reply).unwrap();
        assert!(reply.starts_with("refused:"));
        worker.join().unwrap();
        assert!(observed.nodelay().unwrap());
    }

    #[test]
    fn native_move_round_trip_and_rejection_use_local_protocol() {
        for accepted in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 8];
                stream.read_exact(&mut request).unwrap();
                assert_eq!(
                    crate::native_move::decode_request(&request),
                    Some((175, 94))
                );
                stream.write_all(&[u8::from(accepted)]).unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            });
            assert_eq!(request_move(endpoint, 175, 94).is_ok(), accepted);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_native_move_does_not_hold_the_session() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut game = ProxyGame {
            mover: Some(start_mover(listener.local_addr().unwrap(), 0)),
            ..ProxyGame::default()
        };
        let started = std::time::Instant::now();
        // The game never answers this move; the session must not wait for it.
        game.send_to_server(&[0x5f, 3, 0x2b, 0xc5, 0xe0]);
        assert!(started.elapsed() < Duration::from_millis(200));
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 8];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(
            crate::native_move::decode_request(&request),
            Some((175, 94))
        );
    }

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (local, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        (local, peer)
    }

    #[test]
    fn manual_client_forwards_both_directions_without_openkore() {
        let record = Client::from_record(42, "name = manual\npassthrough = 1\n");
        assert!(record.passthrough);
        let (client, mut client_peer) = pair();
        let (server, mut server_peer) = pair();
        let relay = thread::spawn(move || relay_manual(client, server, None));
        client_peer.write_all(b"client data").unwrap();
        let mut from_client = [0; 11];
        server_peer.read_exact(&mut from_client).unwrap();
        assert_eq!(&from_client, b"client data");
        server_peer.write_all(b"server data").unwrap();
        let mut from_server = [0; 11];
        client_peer.read_exact(&mut from_server).unwrap();
        assert_eq!(&from_server, b"server data");
        client_peer.shutdown(Shutdown::Both).unwrap();
        assert!(relay.join().unwrap().is_ok());
    }

    #[test]
    fn replacing_session_closes_old_sockets_and_routes_to_new_pair() {
        let game = ProxyGame::default();
        let (client, mut client_peer) = pair();
        let (server, mut server_peer) = pair();
        game.activate(&client, &server).unwrap();
        let (new_client, mut new_client_peer) = pair();
        let (new_server, mut new_server_peer) = pair();
        game.activate(&new_client, &new_server).unwrap();
        let mut byte = [0];
        assert_eq!(client_peer.read(&mut byte).unwrap(), 0);
        assert_eq!(server_peer.read(&mut byte).unwrap(), 0);
        game.write(true, b"s");
        game.write(false, b"r");
        new_server_peer.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"s");
        new_client_peer.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"r");
    }

    #[test]
    fn a_disconnect_closes_both_sides_of_the_game() {
        let mut game = ProxyGame::default();
        let (client, mut client_peer) = pair();
        let (server, mut server_peer) = pair();
        game.activate(&client, &server).unwrap();
        game.disconnect();
        let mut byte = [0];
        assert_eq!(client_peer.read(&mut byte).unwrap(), 0);
        assert_eq!(server_peer.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn old_reader_cannot_enqueue_after_session_switch() {
        let game = ProxyGame::default();
        let (client, _) = pair();
        let (server, _) = pair();
        let old = game.activate(&client, &server).unwrap();
        let (new_client, _) = pair();
        let (new_server, _) = pair();
        game.activate(&new_client, &new_server).unwrap();
        // A read may have completed just before shutdown. Model that reader
        // using a separate stream with bytes already available.
        let (reader, mut peer) = pair();
        peer.write_all(b"old session").unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        capture(reader, b'R', sender, &game, old);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_client_that_stops_sending_is_told_apart_from_one_that_closes() {
        let game = ProxyGame::default();
        let (client, _) = pair();
        let (server, _) = pair();
        let generation = game.activate(&client, &server).unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();

        let (silent, _open) = pair();
        silent
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(
            capture(silent, b'S', sender.clone(), &game, generation),
            Ended::Silent
        );
        let (closed, peer) = pair();
        drop(peer);
        assert_eq!(
            capture(closed, b'S', sender, &game, generation),
            Ended::Closed
        );
    }

    #[test]
    fn write_failure_invalidates_session_instead_of_retrying_dead_socket() {
        let game = ProxyGame::default();
        let (client, _) = pair();
        let (server, _) = pair();
        game.activate(&client, &server).unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        game.write(true, b"fails");
        assert!(lock(&game.inner).is_none());
        game.write(true, b"ignored until next session");
        let (client, _) = pair();
        let (server, _) = pair();
        game.activate(&client, &server).unwrap();
        assert!(lock(&game.inner).is_some());
    }

    const QUICK: Settings = Settings {
        direct_kore: false,
        trace: false,
        diagnostics: false,
        passthrough: false,
        native_movement: false,
        drain: Duration::from_millis(200),
        silence: None,
        on_silence: |_, _| {},
    };

    fn accept_kore(kore: &TcpListener) -> TcpStream {
        kore.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match kore.accept() {
                Ok((remote, _)) => {
                    remote.set_nonblocking(false).unwrap();
                    remote
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    return remote;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "xKore link timed out");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        }
    }

    #[test]
    fn manual_connection_never_attaches_to_the_existing_bot() {
        for forced in [false, true] {
            let kore = TcpListener::bind("127.0.0.1:0").unwrap();
            kore.set_nonblocking(true).unwrap();
            let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = PortMap {
                role: Role::Map,
                target: 5121,
                proxy: 0,
                alternate: upstream.local_addr().unwrap().port(),
            };
            let (client, mut game) = pair();
            let sessions: Sessions = Arc::default();
            let held = sessions.clone();
            let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
            let relay = thread::spawn(move || {
                connect(
                    client,
                    port,
                    bridge,
                    held,
                    Settings {
                        passthrough: forced,
                        diagnostics: forced,
                        ..QUICK
                    },
                    Client::from_record(1, if forced { "" } else { "passthrough = 1\n" }),
                    Path::new("unused"),
                )
            });
            let (mut server, _) = upstream.accept().unwrap();
            game.write_all(b"hello").unwrap();
            let mut data = [0; 5];
            server.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"hello");
            server.write_all(b"world").unwrap();
            game.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"world");
            assert_eq!(kore.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert!(lock(&sessions).is_empty());
            game.shutdown(Shutdown::Both).unwrap();
            relay.join().unwrap().unwrap();
        }
    }

    #[test]
    fn transport_only_forwards_movement_unchanged_without_native_ipc() {
        let args = crate::redirect::Arguments::parse_from(
            ["--config", "unused.ini", "--transport-only"]
                .into_iter()
                .map(Into::into),
        )
        .unwrap();
        let settings = crate::redirect::relay_settings(
            "kore_direct = true\nnative_movement = true\nclient_silence_seconds = 0\ntransport_diagnostics = true\n",
            args.transport_only,
        );
        let native = TcpListener::bind("127.0.0.1:0").unwrap();
        native.set_nonblocking(true).unwrap();
        let kore = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = PortMap {
            role: Role::Map,
            target: 5121,
            proxy: 0,
            alternate: upstream.local_addr().unwrap().port(),
        };
        let (client, mut game) = pair();
        let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
        let sessions: Sessions = Arc::default();
        let held = sessions.clone();
        let record = format!("move_port = {}\n", native.local_addr().unwrap().port());
        let connection = thread::spawn(move || {
            connect(
                client,
                port,
                bridge,
                held,
                settings,
                Client::from_record(1, &record),
                Path::new("unused"),
            )
        });
        let (mut server, _) = upstream.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        game.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut remote = accept_kore(&kore);
        game.write_all(b"ready").unwrap();
        let mut outgoing = [0; 8];
        remote.read_exact(&mut outgoing).unwrap();
        assert_eq!(&outgoing, b"S\x05\x00ready");
        remote.write_all(&outgoing).unwrap();
        let mut ready = [0; 5];
        server.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        let movement = [0x5f, 0x03, 1, 0x84, 0];
        remote
            .write_all(&[b'S', 5, 0, 0x5f, 0x03, 1, 0x84, 0])
            .unwrap();
        let mut actual = [0; 5];
        server.read_exact(&mut actual).unwrap();
        assert_eq!(
            actual, movement,
            "legacy native configuration must not swallow this packet"
        );
        assert_eq!(
            native.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        server.write_all(b"reply").unwrap();
        let mut response = [0; 8];
        remote.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"R\x05\x00reply");
        remote.write_all(&response).unwrap();
        let mut received = [0; 5];
        game.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"reply");
        game.shutdown(Shutdown::Both).unwrap();
        server.shutdown(Shutdown::Both).unwrap();
        let relays: Vec<_> = lock(&sessions).drain().map(|(_, relay)| relay).collect();
        for relay in relays {
            relay.stop();
        }
        connection.join().unwrap().unwrap();
    }

    #[test]
    fn direct_proxy_holds_initial_login_for_a_late_local_sdk() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let pending = tokio::net::TcpSocket::new_v4().unwrap();
        pending.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let kore_address = pending.local_addr().unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = PortMap {
            role: Role::Login,
            target: 6900,
            proxy: 0,
            alternate: upstream.local_addr().unwrap().port(),
        };
        let (client, mut game) = pair();
        let sessions: Sessions = Arc::default();
        let held = sessions.clone();
        let connection = thread::spawn(move || {
            connect(
                client,
                port,
                Bridge::new(kore_address.to_string()),
                held,
                Settings {
                    direct_kore: true,
                    ..QUICK
                },
                Client::from_record(1, ""),
                Path::new("unused"),
            )
        });
        let (mut server, _) = upstream.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        game.write_all(b"login").unwrap();
        assert!(matches!(
            server.read(&mut [0; 5]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        let kore = pending.listen(4).unwrap().into_std().unwrap();
        let mut remote = accept_kore(&kore);
        let mut frame = [0; 8];
        remote.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"S\x05\x00login");
        remote.write_all(&frame).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut actual = [0; 5];
        server.read_exact(&mut actual).unwrap();
        assert_eq!(&actual, b"login");
        game.shutdown(Shutdown::Both).unwrap();
        server.shutdown(Shutdown::Both).unwrap();
        let relays: Vec<_> = lock(&sessions).drain().map(|(_, relay)| relay).collect();
        for relay in relays {
            relay.stop();
        }
        connection.join().unwrap().unwrap();
    }

    #[test]
    fn server_close_reaches_the_client_after_kore_echoes_the_last_bytes() {
        let kore = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = PortMap {
            role: Role::Map,
            target: 5121,
            proxy: 0,
            alternate: upstream.local_addr().unwrap().port(),
        };
        let (client, mut client_peer) = pair();
        let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
        // Listeners hold the sessions in the proxy; dropping them stops the relay.
        let sessions: Sessions = Arc::default();
        let held = sessions.clone();
        let game = Client::from_record(1, "");
        thread::spawn(move || {
            connect(client, port, bridge, held, QUICK, game, Path::new("unused"))
        });
        let (mut server, _) = upstream.accept().unwrap();
        let mut remote = accept_kore(&kore);

        server.write_all(b"bye").unwrap();
        drop(server);
        let closed = std::time::Instant::now();
        let mut frame = [0; 6];
        remote.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"R\x03\x00bye");
        remote.write_all(&frame).unwrap();

        let mut received = Vec::new();
        client_peer
            .set_read_timeout(Some(QUICK.drain + Duration::from_secs(2)))
            .unwrap();
        client_peer
            .read_to_end(&mut received)
            .expect("the client never saw the server close");
        assert_eq!(received, b"bye");
        assert!(closed.elapsed() >= QUICK.drain, "closed before the drain");
    }

    #[test]
    fn custom_map_port_keeps_native_movement_when_selected() {
        let native = TcpListener::bind("127.0.0.1:0").unwrap();
        let kore = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut port = crate::redirect::ports::parse("map_port = 7300").unwrap()[2];
        port.alternate = upstream.local_addr().unwrap().port();
        let (client, game) = pair();
        let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
        let sessions: Sessions = Arc::default();
        let held = sessions.clone();
        let record = format!("move_port = {}\n", native.local_addr().unwrap().port());
        let connection = thread::spawn(move || {
            connect(
                client,
                port,
                bridge,
                held,
                Settings {
                    native_movement: true,
                    ..QUICK
                },
                Client::from_record(1, &record),
                Path::new("unused"),
            )
        });
        let (mut server, _) = upstream.accept().unwrap();
        let mut remote = accept_kore(&kore);
        remote.write_all(b"S\x05\x00\x5f\x03\x2b\xc5\xe0").unwrap();
        let mut request = accept_kore(&native);
        let mut bytes = [0; 8];
        request.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"KMV1\xaf\x00\x5e\x00");
        request.write_all(&[1]).unwrap();
        server.set_nonblocking(true).unwrap();
        assert_eq!(
            server.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        game.shutdown(Shutdown::Both).unwrap();
        server.shutdown(Shutdown::Both).unwrap();
        let relays: Vec<_> = lock(&sessions).drain().map(|(_, relay)| relay).collect();
        for relay in relays {
            relay.stop();
        }
        connection.join().unwrap().unwrap();
    }

    #[test]
    fn direct_kore_keeps_named_settings_without_dispatcher_negotiation() {
        let folder = std::env::temp_dir().join(format!(
            "korebridge-direct-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let account = folder.join("local-test");
        fs::create_dir_all(&account).unwrap();
        fs::write(account.join("config.txt"), "attackAuto 0\n").unwrap();
        let kore = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = PortMap {
            role: Role::Map,
            target: 7300,
            proxy: 0,
            alternate: upstream.local_addr().unwrap().port(),
        };
        let (client, mut client_peer) = pair();
        let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
        let sessions: Sessions = Arc::default();
        let held = sessions.clone();
        let root = folder.clone();
        thread::spawn(move || {
            connect(
                client,
                port,
                bridge,
                held,
                Settings {
                    direct_kore: true,
                    ..QUICK
                },
                Client::from_record(1, "name = local-test\n"),
                &root,
            )
            .unwrap()
        });
        let (mut server, _) = upstream.accept().unwrap();
        let mut remote = accept_kore(&kore);
        let mut header = [0; 3];
        remote.read_exact(&mut header).unwrap();
        assert_eq!(header[0], b'C', "a direct OpenKore must not receive N");
        let mut payload = vec![0; u16::from_le_bytes([header[1], header[2]]) as usize];
        remote.read_exact(&mut payload).unwrap();
        assert_eq!(payload, b"config.txt\nattackAuto 0\n");
        server.write_all(b"live").unwrap();
        let mut frame = [0; 7];
        remote.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"R\x04\x00live");
        remote.write_all(&frame).unwrap();
        let mut output = [0; 4];
        client_peer
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client_peer.read_exact(&mut output).unwrap();
        assert_eq!(&output, b"live");
        for (_, relay) in lock(&sessions).drain() {
            relay.stop();
        }
        fs::remove_file(account.join("config.txt")).unwrap();
        fs::remove_dir(account).unwrap();
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn a_games_new_connection_replaces_only_its_own_relay() {
        let kore = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = PortMap {
            role: Role::Map,
            target: 5121,
            proxy: 0,
            alternate: upstream.local_addr().unwrap().port(),
        };
        let sessions: Sessions = Arc::default();
        let bridge = Bridge::new(kore.local_addr().unwrap().to_string());
        let launch = |pid| {
            let (client, peer) = pair();
            let sessions = sessions.clone();
            let bridge = bridge.clone();
            let game = Client::from_record(pid, "");
            thread::spawn(move || {
                connect(
                    client,
                    port,
                    bridge,
                    sessions,
                    QUICK,
                    game,
                    Path::new("unused"),
                )
                .unwrap()
            });
            let (upstream_peer, _) = upstream.accept().unwrap();
            (peer, upstream_peer, accept_kore(&kore))
        };
        let (mut old_client, _old_server, mut old_kore) = launch(7);
        let (mut other_client, _other_server, mut other_kore) = launch(8);
        let (mut new_client, _new_server, mut new_kore) = launch(7);
        let _ = old_kore.write_all(&crate::frame::encode(b'R', b"stale"));
        new_kore
            .write_all(&crate::frame::encode(b'R', b"fresh"))
            .unwrap();
        other_kore
            .write_all(&crate::frame::encode(b'R', b"other"))
            .unwrap();
        let mut output = [0; 5];
        new_client.read_exact(&mut output).unwrap();
        assert_eq!(&output, b"fresh");
        assert_eq!(old_client.read(&mut output).unwrap(), 0);
        other_client.read_exact(&mut output).unwrap();
        assert_eq!(&output, b"other", "another game's relay was replaced");
        for (_, relay) in lock(&sessions).drain() {
            relay.stop();
        }
    }

    #[test]
    fn character_select_and_map_carry_the_settings_and_login_does_not() {
        assert!(Role::Character.carries_settings());
        assert!(Role::Map.carries_settings());
        assert!(!Role::Login.carries_settings());
    }

    #[test]
    fn a_record_names_the_game_and_its_movement_port() {
        let client = Client::from_record(42, "name = beta\nmove_port = 34014\n");
        assert_eq!(client.name.as_deref(), Some("beta"));
        assert_eq!(client.move_port, 34014);
        let unknown = Client::from_record(0, "");
        assert_eq!(unknown.name, None);
        assert_eq!(unknown.move_port, crate::native_move::DEFAULT_PORT);
    }

    #[test]
    fn a_command_reaches_the_session_of_the_game_that_sent_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sessions: Sessions = Arc::default();
        // `capture` stands for the relay's capture threads, the channel's only owners.
        let (capture, mut received) = unbounded_channel();
        let relay = ActiveRelay {
            game: ProxyGame::default(),
            stop: oneshot::channel().0,
            commands: capture.downgrade(),
        };
        lock(&sessions).insert(std::process::id(), relay);
        let serving = sessions.clone();
        thread::spawn(move || serve_commands(listener, serving));
        let ask = |line: &[u8]| {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.write_all(line).unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        };

        assert_eq!(ask(b"kb off\n"), "ok\n");
        let frame = received.try_recv().unwrap();
        assert_eq!((frame.kind, frame.payload), (b'X', b"kb off".to_vec()));
        assert!(ask(&[1, 10]).starts_with("refused"));

        // The relay ends while its entry stays: the channel must close all the same, so
        // the session's bridge stops instead of holding OpenKore for a dead game.
        drop(capture);
        assert!(ask(b"kb\n").contains("has ended"));
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        lock(&sessions).clear();
        assert!(ask(b"kb\n").starts_with("refused: process"));
    }
}
