# Testing

[Documentation](README.md) · [Validation](validation.md)

Run compiler commands sequentially with one job:

```powershell
cargo fmt --all -- --check
cargo test --locked --jobs 1
cargo clippy --locked --all-targets --jobs 1 -- -D warnings
cargo test --locked --target i686-pc-windows-msvc --jobs 1 --no-default-features --lib --tests
cargo test --locked --target i686-pc-windows-msvc --jobs 1
cargo clippy --locked --all-targets --target i686-pc-windows-msvc --jobs 1 -- -D warnings
cargo build --locked --release --target i686-pc-windows-msvc --jobs 1
```

The source suite uses synthetic local peers. It covers framing, ordered
Send/Recv, settings exchange, reconnect, stalled peers, session replacement,
optional movement IPC rejection, route parsing, and a `--check-config`
subprocess. The configuration check opens no WinDivert handle or client socket.
It is not a live route test.

## Transport latency

The production `Bridge` and `KoreLink` can be measured without a game or a
driver:

```powershell
cargo run --locked --release --bin stalkore-transport-bench --jobs 1 -- \
  --samples 200 --warmup 20
cargo run --locked --release --bin stalkore-transport-bench --jobs 1 -- \
  --samples 200 --warmup 20 --burst 16 --read-delay-ms 1
```

The command starts a hidden local echo peer and checks every sequence and
payload before recording the round trip. It prints p50/p95/p99 in
microseconds for 64, 512 and 4096-byte frames. The first command measures the
transport path with no injected wait; the second deliberately models a slow
peer and demonstrates queueing under a burst. `TCP_NODELAY` stays enabled on
the production link in both cases.

This is a transport budget, not OpenKore decision latency. OpenKore still
wakes its own main loop according to `sleepTime`, parses packets and runs AI.
Lowering that setting can reduce decision latency, but it is an OpenKore CPU
trade-off and must be measured in the selected profile. NetRedirect cannot
remove that external scheduling boundary.

The link writer uses one vectored write for the frame header and payload, and
the reader amortizes buffer compaction across a burst. These changes preserve
the frame contract and ordering while removing a per-frame allocation and
copy from the hot path.

An SDK consumer needs separate mock-provider and request-lifecycle tests.
A real client acceptance run must identify the exact client and SDK builds,
show continuous bidirectional operation and reconnect, and distinguish
SDK-native action outcomes from the external relay's outcomes. Keep account
data and packet contents out of reports.
