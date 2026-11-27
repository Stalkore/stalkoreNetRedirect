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

An SDK consumer needs separate mock-provider and request-lifecycle tests.
A real client acceptance run must identify the exact client and SDK builds,
show continuous bidirectional operation and reconnect, and distinguish
SDK-native action outcomes from the external relay's outcomes. Keep account
data and packet contents out of reports.
