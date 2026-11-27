//! Routes traffic between the game client and OpenKore, and keeps the link up.
//!
//! Behaviour and timings follow NetRedirect, the DLL OpenKore ships for X-Kore
//! (`src/auto/XSTools/win32/netredirect.cpp`).

use std::fmt::Display;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval_at, sleep, sleep_until, timeout, Instant};

use crate::frame::Frame;
use crate::link::KoreLink;
use crate::settings::profiles;
use crate::settings::Store;

/// How long a named bridge's first attempt keeps trying OpenKore before the game's packets
/// go past it. The bot's OpenKore restarts X-Kore after every connection the game ends and
/// refuses for about a second meanwhile; a character server login that went straight to
/// the server then left the bot without its session (2026-11-09).
const KORE_PATIENCE: Duration = Duration::from_secs(10);
/// Between those tries.
const KORE_RETRY: Duration = Duration::from_millis(200);
/// A local direct connection should not miss startup while Windows holds a
/// refused connect for longer than the initial relay grace period.
const LOCAL_GRACE: Duration = Duration::from_millis(250);
const LOCAL_CONNECT_RETRY: Duration = Duration::from_millis(40);

/// The game client's side of the bridge.
pub trait GameClient {
    /// Puts bytes on the wire to the RO server.
    fn send_to_server(&mut self, payload: &[u8]);
    /// Hands bytes to the game client as if the RO server had sent them.
    fn deliver_to_client(&mut self, payload: &[u8]);
    /// Ends the game's connection to the RO server, as OpenKore's relog asks (`D`):
    /// standalone, OpenKore closes its own socket; attached, the socket is the game's.
    fn disconnect(&mut self) {}
}

#[derive(Clone)]
pub struct Bridge {
    /// OpenKore's X-Kore server as `host:port`. Resolved again on every attempt, so a
    /// VM that comes back on a new address is still found.
    pub kore: String,
    /// With a name, `kore` is a dispatcher rather than OpenKore: it hears the name
    /// in an `N` frame and answers with a `P` frame holding the port, on the same
    /// host, of that bot's OpenKore. Several clients on one machine then share one
    /// `kore` setting and still reach one OpenKore each.
    pub name: Option<String>,
    /// How long one connect to `kore` may take before it is abandoned for a retry.
    /// A dispatcher on a VM that is down would otherwise hang on the TCP SYN.
    pub connect_within: Duration,
    pub negotiate_within: Duration,
    /// OpenKore only sends its own keep-alive after hearing from us, so this
    /// ping is also what keeps `silence_limit` from tripping on a quiet game.
    pub ping_every: Duration,
    pub silence_limit: Duration,
    /// How long a single forward to OpenKore may block before the link is dropped.
    /// A forward blocks when OpenKore has stopped reading, and the captured channel
    /// is not drained while it blocks, so without this it would grow without end.
    pub send_stall_limit: Duration,
    pub retry_every: Duration,
    /// The game's OpenKore settings folder, sent to OpenKore in `C` frames when the
    /// link connects and whenever a file changes; files OpenKore sends back are
    /// written there. See [`crate::settings`].
    pub settings: Option<PathBuf>,
    pub settings_poll: Duration,
    /// Receives lifecycle diagnostics. The default is silent; the DLL writes them
    /// to its timestamped log without coupling this transport to a logging crate.
    pub status: fn(&str),
    /// Put before every status line, so one log can hold several games' lines.
    pub label: String,
}

impl Bridge {
    pub fn new(kore: impl Into<String>) -> Self {
        Bridge {
            kore: kore.into(),
            name: None,
            connect_within: Duration::from_secs(5),
            negotiate_within: Duration::from_secs(5),
            ping_every: Duration::from_secs(5),
            silence_limit: Duration::from_secs(600),
            send_stall_limit: Duration::from_secs(10),
            retry_every: Duration::from_secs(3),
            settings: None,
            settings_poll: Duration::from_secs(2),
            status: |_| {},
            label: String::new(),
        }
    }

    /// Runs until every sender of `captured` is dropped.
    ///
    /// The hook sends everything it intercepts through `captured`, connected
    /// or not: `S` for bytes the client sent, `R` for bytes the server sent.
    /// With OpenKore up they go to it, and its `S`/`R` frames come back to
    /// `game`. With OpenKore down they go straight to `game`, so the client
    /// keeps playing. Having the hook never decide this itself is what keeps
    /// the two paths from reordering bytes when the link flips.
    pub async fn run(&self, mut captured: UnboundedReceiver<Frame>, mut game: impl GameClient) {
        let mut initial = true;
        while self
            .attempt(&mut captured, &mut game, initial)
            .await
            .is_ok()
        {
            initial = false;
        }
        self.report_status("capture channel closed; relay stopped");
    }

    /// Resolves once OpenKore accepts a link, which is then closed.
    ///
    /// A dispatcher starts a stopped OpenKore on first contact but answers before
    /// it listens, and a login that beats it is passed through, leaving the bot
    /// without the session it needs. A launcher awaits this before the game.
    pub async fn wait_ready(&self, within: Duration) -> io::Result<()> {
        timeout(within, async {
            while self.connect().await.is_err() {
                sleep(self.retry_every).await;
            }
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("OpenKore behind {} is not listening", self.kore),
            )
        })
    }

    /// One connection attempt, the session it opens, and the wait before the next.
    async fn attempt(
        &self,
        captured: &mut UnboundedReceiver<Frame>,
        game: &mut impl GameClient,
        initial: bool,
    ) -> Result<(), HookGone> {
        let started = Instant::now();
        // With a dispatcher the OpenKore is the bot's own and comes back: wait for it.
        let patience = if initial && self.name.is_some() {
            KORE_PATIENCE
        } else {
            Duration::ZERO
        };
        let local_direct = initial
            && self.name.is_none()
            && self
                .kore
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|address| address.ip().is_loopback());
        let mut connecting = pin!(async {
            if local_direct {
                self.connect_local_initial(started + LOCAL_GRACE).await
            } else {
                self.connect_patiently(started + patience).await
            }
        });
        // A new RO connection may already have queued its map-login packet.
        // Give the local xKore negotiation a bounded head start so that packet
        // cannot race past OpenKore and leave its state stuck before IN_GAME.
        // After this grace period, or on reconnect, retain normal pass-through.
        let connection = if initial {
            tokio::select! {
                result = &mut connecting => result,
                () = sleep(patience.max(LOCAL_GRACE)) =>
                    pass_through(captured, game, &mut connecting).await?,
            }
        } else {
            pass_through(captured, game, &mut connecting).await?
        };
        match connection {
            Ok(link) => {
                self.report_status("connected to OpenKore");
                self.session(link, captured, game).await?;
            }
            Err(error) => self.report_status(format_args!("OpenKore connection failed: {error}")),
        }
        pass_through(captured, game, sleep_until(started + self.retry_every)).await?;
        Ok(())
    }

    /// Connects, trying again every `KORE_RETRY` until `until`; once when that has passed.
    async fn connect_patiently(&self, until: Instant) -> io::Result<KoreLink> {
        loop {
            match self.connect().await {
                Err(_) if Instant::now() + KORE_RETRY < until => sleep(KORE_RETRY).await,
                result => return result,
            }
        }
    }

    async fn connect_local_initial(&self, until: Instant) -> io::Result<KoreLink> {
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "local OpenKore did not become ready during initial grace",
                ));
            }
            match timeout(remaining.min(LOCAL_CONNECT_RETRY), self.connect()).await {
                Ok(Ok(link)) => return Ok(link),
                Ok(Err(_)) | Err(_) => {
                    sleep(LOCAL_CONNECT_RETRY.min(until.saturating_duration_since(Instant::now())))
                        .await;
                }
            }
        }
    }

    async fn connect(&self) -> io::Result<KoreLink> {
        let Some(name) = &self.name else {
            return self.dial(self.kore.as_str()).await;
        };
        let mut dispatcher = self.dial(self.kore.as_str()).await?;
        dispatcher.send(b'N', name.as_bytes()).await?;
        let offer = timeout(self.negotiate_within, dispatcher.recv())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no port offered"))??;
        let port = match offer {
            Some(Frame {
                kind: b'P',
                payload,
            }) if payload.len() == 2 => u16::from_le_bytes([payload[0], payload[1]]),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "no port offered",
                ))
            }
        };
        // rsplit keeps a bracketed IPv6 host whole
        let host = self
            .kore
            .rsplit_once(':')
            .map_or(self.kore.as_str(), |(host, _)| host);
        self.dial(&format!("{host}:{port}")).await
    }

    /// Connects to `addr`, giving up after `connect_within` so a dead host cycles
    /// into the retry wait instead of hanging on the TCP SYN.
    async fn dial(&self, addr: &str) -> io::Result<KoreLink> {
        timeout(self.connect_within, KoreLink::connect(addr))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "connecting to OpenKore timed out")
            })?
    }

    /// Relays between the game and a connected OpenKore until the link drops.
    async fn session(
        &self,
        mut link: KoreLink,
        captured: &mut UnboundedReceiver<Frame>,
        game: &mut impl GameClient,
    ) -> Result<(), HookGone> {
        let mut ping = interval_at(Instant::now() + self.ping_every, self.ping_every);
        let mut silence = pin!(sleep(self.silence_limit));
        let mut settings_send = pin!(sleep(Duration::from_millis(1)));
        let mut profiles = match self
            .settings
            .as_ref()
            .filter(|root| profiles::enabled(root))
        {
            Some(root) => match profiles::Session::new(root.clone()) {
                Ok(session) => Some(session),
                Err(error) => {
                    self.report_status(format_args!("Character settings could not start: {error}"));
                    return Ok(());
                }
            },
            None => None,
        };
        let mut settings = self
            .settings
            .clone()
            .filter(|_| profiles.is_none())
            .map(Store::new);
        if let Some(store) = &mut settings {
            if !self.send_settings(&mut link, store.snapshot()).await {
                return Ok(());
            }
        }
        let mut poll = interval_at(Instant::now() + self.settings_poll, self.settings_poll);
        loop {
            tokio::select! {
                frame = link.recv() => match frame {
                    Ok(Some(frame)) => {
                        silence.as_mut().reset(Instant::now() + self.silence_limit);
                        if frame.kind == b'C' {
                            if let Some(session) = profiles.as_mut() {
                                let result = if frame.payload.starts_with(crate::settings::transfer::PREFIX) {
                                    session.receive(&frame.payload)
                                } else {
                                    session.keep_account_report(&frame.payload)
                                };
                                if let Err(error) = result {
                                    self.report_status(format_args!("Character settings refused: {error}"));
                                    if error.kind() != io::ErrorKind::Interrupted {
                                        let _ = session.fail(&error.to_string());
                                    }
                                }
                                continue;
                            }
                        }
                        match (&mut settings, frame.kind) {
                            (Some(store), b'C') => match store.write(&frame.payload) {
                                Ok(name) => self.report_status(format_args!("OpenKore changed {name}; kept beside the game")),
                                Err(error) => self.report_status(format_args!("OpenKore settings not kept: {error}")),
                            },
                            _ => route(game, &frame),
                        }
                    }
                    Ok(None) => {
                        self.report_status("OpenKore closed the connection; reconnecting");
                        return Ok(());
                    }
                    Err(error) => {
                        self.report_status(format_args!("OpenKore receive failed: {error}; reconnecting"));
                        return Ok(());
                    }
                },
                frame = captured.recv() => {
                    let frame = frame.ok_or(HookGone)?;
                    // A forward that blocks past the limit means OpenKore has stopped
                    // reading; dropping the link keeps the channel from growing and
                    // lets pass-through drain what is queued straight to the game.
                    let sent = timeout(self.send_stall_limit, forward(&mut link, &frame)).await;
                    if !matches!(sent, Ok(Ok(()))) {
                        match sent {
                            Ok(Err(error)) => self.report_status(format_args!("OpenKore send failed: {error}; reconnecting")),
                            Err(_) => self.report_status("OpenKore stopped reading; reconnecting"),
                            Ok(Ok(())) => unreachable!(),
                        }
                        // OpenKore will never send it back, and the game still needs it.
                        route(game, &frame);
                        return Ok(());
                    }
                }
                _ = ping.tick() => {
                    if let Err(error) = link.send(b'K', &[]).await {
                        self.report_status(format_args!("OpenKore keep-alive failed: {error}; reconnecting"));
                        return Ok(());
                    }
                }
                () = &mut silence => {
                    self.report_status("OpenKore watchdog expired; reconnecting");
                    return Ok(());
                },
                () = &mut settings_send, if profiles.as_ref().is_some_and(profiles::Session::has_outgoing) => {
                    settings_send.as_mut().reset(Instant::now() + Duration::from_millis(1));
                    match profiles.as_mut().expect("profile transfer is active").next_frame() {
                        Ok(Some(frame)) => if !self.send_settings(&mut link, vec![frame]).await { return Ok(()); },
                        Ok(None) => {},
                        Err(error) => {
                            self.report_status(format_args!("Character settings transfer failed: {error}"));
                            let _ = profiles.as_mut().expect("profile transfer is active").fail(&error.to_string());
                        }
                    }
                }
                _ = poll.tick(), if settings.is_some() || profiles.is_some() => {
                    if let Some(session) = profiles.as_mut() {
                        if let Err(error) = session.poll() {
                            self.report_status(format_args!("Character settings refresh failed: {error}"));
                            let _ = session.fail(&error.to_string());
                        }
                        continue;
                    }
                    let changed = settings.as_mut().map(Store::changes).unwrap_or_default();
                    if !self.send_settings(&mut link, changed).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// False when the link failed and has to be dialed again.
    async fn send_settings(&self, link: &mut KoreLink, files: Vec<Frame>) -> bool {
        for file in files {
            let name = file
                .payload
                .split(|&byte| byte == b'\n')
                .next()
                .unwrap_or_default();
            let name = String::from_utf8_lossy(name).into_owned();
            // A larger file would be split across frames, and OpenKore reads one per file.
            if file.payload.len() > usize::from(u16::MAX) {
                self.report_status(format_args!("{name} is over 64 KiB; not sent to OpenKore"));
                continue;
            }
            // Same limit as a forward: while this waits, game traffic waits behind it.
            match timeout(self.send_stall_limit, link.send(b'C', &file.payload)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    self.report_status(format_args!(
                        "OpenKore settings send failed: {error}; reconnecting"
                    ));
                    return false;
                }
                Err(_) => {
                    self.report_status("OpenKore stopped reading settings; reconnecting");
                    return false;
                }
            }
            self.report_status(format_args!("{name} sent to OpenKore"));
        }
        true
    }

    fn report_status(&self, message: impl Display) {
        (self.status)(&format!("{}{message}", self.label));
    }
}

/// Every sender of the captured channel is gone: the hook was removed.
struct HookGone;

/// Awaits `until`, sending captured traffic straight to the game meanwhile.
///
/// A refused connect to localhost takes about two seconds on Windows; the
/// game cannot stall for that long.
async fn pass_through<T>(
    captured: &mut UnboundedReceiver<Frame>,
    game: &mut impl GameClient,
    until: impl Future<Output = T>,
) -> Result<T, HookGone> {
    let mut until = pin!(until);
    loop {
        tokio::select! {
            out = &mut until => return Ok(out),
            frame = captured.recv() => route(game, &frame.ok_or(HookGone)?),
        }
    }
}

fn route(game: &mut impl GameClient, frame: &Frame) {
    match frame.kind {
        b'S' => game.send_to_server(&frame.payload),
        b'R' => game.deliver_to_client(&frame.payload),
        b'D' => game.disconnect(),
        // Keep-alives, and kinds there is nowhere to deliver.
        _ => {}
    }
}

async fn forward(link: &mut KoreLink, frame: &Frame) -> io::Result<()> {
    // OpenKore appends `R` payloads to one byte stream, so a split is invisible
    // to it. `S` payloads are single client packets, far below the limit.
    for part in frame.payload.chunks(u16::MAX as usize) {
        link.send(frame.kind, part).await?;
    }
    Ok(())
}
