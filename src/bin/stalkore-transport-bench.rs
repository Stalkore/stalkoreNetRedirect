//! Cross-process loopback RTT through the production Bridge and KoreLink.
//!
//! This is an offline transport benchmark. It does not start a game, WinDivert,
//! or OpenKore; the child process is a small framed echo peer. The measured
//! number therefore isolates the Stalkore transport from OpenKore's own main
//! loop and packet processing.

use stalkore_net_redirect::{
    bridge::{Bridge, GameClient},
    frame::{encode, Frame},
};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

struct Peer(Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Observed(UnboundedSender<Frame>);

impl GameClient for Observed {
    fn send_to_server(&mut self, bytes: &[u8]) {
        self.deliver_to_client(bytes);
    }

    fn deliver_to_client(&mut self, bytes: &[u8]) {
        let _ = self.0.send(Frame {
            kind: b'R',
            payload: bytes.to_vec(),
        });
    }
}

fn echo(nodelay: bool, read_delay: u64) -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    println!("{}", listener.local_addr()?);
    io::stdout().flush()?;
    let (mut stream, _) = listener.accept()?;
    stream.set_nodelay(nodelay)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    stream.write_all(&encode(b'R', b"ready"))?;
    loop {
        std::thread::sleep(Duration::from_millis(read_delay));
        let mut header = [0; 3];
        match stream.read_exact(&mut header) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let mut payload = vec![0; u16::from_le_bytes([header[1], header[2]]) as usize];
        stream.read_exact(&mut payload)?;
        if header[0] == b'K' {
            continue;
        }
        header[0] = b'R';
        // Separate writes model a small peer that emits a header and body in
        // different syscalls. This keeps the benchmark sensitive to framing
        // and peer-side Nagle policy without changing the production path.
        stream.write_all(&header)?;
        stream.write_all(&payload)?;
    }
}

async fn measure(
    nodelay: bool,
    samples: usize,
    warmup: usize,
    burst: usize,
    read_delay: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--echo",
            if nodelay { "1" } else { "0" },
            &read_delay.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut peer = Peer(command.spawn()?);
    let stdout = peer.0.stdout.take().ok_or("echo peer has no stdout")?;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = ready_tx.send(result);
    });
    let address = ready_rx.recv_timeout(Duration::from_secs(10))??;
    let bridge = Bridge::new(address.trim());
    let (capture, receiver) = unbounded_channel();
    let (observed, mut received) = unbounded_channel();
    let task = tokio::spawn(async move { bridge.run(receiver, Observed(observed)).await });
    let ready = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await?
        .ok_or("relay closed before readiness")?;
    if ready.payload != b"ready" {
        return Err("missing readiness handshake".into());
    }

    for size in [64, 512, 4096] {
        let mut timings = Vec::with_capacity(samples);
        for base in (0..samples + warmup).step_by(burst) {
            let mut sent = Vec::new();
            for sequence in base..(base + burst).min(samples + warmup) {
                let mut payload = vec![0xa5; size];
                payload[..8].copy_from_slice(&(sequence as u64).to_le_bytes());
                let start = Instant::now();
                capture.send(Frame {
                    kind: b'S',
                    payload: payload.clone(),
                })?;
                sent.push((sequence, payload, start));
            }
            for (sequence, payload, start) in sent {
                let reply = tokio::time::timeout(Duration::from_secs(5), received.recv())
                    .await?
                    .ok_or("relay closed during measurement")?;
                if reply.payload != payload {
                    return Err("corrupt, duplicate or reordered reply".into());
                }
                if sequence >= warmup {
                    timings.push(start.elapsed().as_nanos());
                }
            }
        }
        timings.sort_unstable();
        let percentile = |p: usize| timings[(timings.len() * p).div_ceil(100) - 1] as f64 / 1000.0;
        println!(
            "{nodelay},{size},{samples},{:.3},{:.3},{:.3},{burst},{read_delay}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
    drop(capture);
    tokio::time::timeout(Duration::from_secs(5), task).await??;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--echo") {
        let nodelay = args.get(1).map(String::as_str) == Some("1");
        let read_delay = args.get(2).ok_or("missing read delay")?.parse()?;
        return Ok(echo(nodelay, read_delay)?);
    }

    let mut samples = 100usize;
    let mut warmup = 10usize;
    let mut burst = 1usize;
    let mut read_delay = 0u64;
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        match pair[0].as_str() {
            "--samples" => samples = pair[1].parse()?,
            "--warmup" => warmup = pair[1].parse()?,
            "--burst" => burst = pair[1].parse()?,
            "--read-delay-ms" => read_delay = pair[1].parse()?,
            _ => return Err("usage: stalkore-transport-bench [options]".into()),
        }
    }
    if !pairs.remainder().is_empty()
        || !(1..=100_000).contains(&samples)
        || warmup > 10_000
        || !(1..=64).contains(&burst)
        || read_delay > 100
    {
        return Err("invalid sample/warmup/burst/read-delay value".into());
    }

    println!("peer_nodelay,payload_bytes,samples,p50_us,p95_us,p99_us,burst,read_delay_ms");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for nodelay in [true, false] {
        runtime.block_on(measure(nodelay, samples, warmup, burst, read_delay))?;
    }
    Ok(())
}
