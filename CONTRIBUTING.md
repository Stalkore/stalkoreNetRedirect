# Contributing

Keep transport policy independent of native client addresses and private
SDK implementation details. If a client plugin becomes necessary, it must
consume public stalkoreSdkApi service tables; stalkoreSdk privately owns
the client adapter and dispatcher.

Use Rust for project code and tests, English for project text, and
sequential Cargo commands with one job on the Windows development host.
Preserve frame order, reconnect, fallback, and bounded failure behavior.
Run [Testing](docs/testing.md) before submitting a change.

Do not commit credentials, account identifiers, packet captures,
client binaries, dumps, or local installation paths. Document what
each test proves and what remains unverified. A new native operation
requires reviewed adapter evidence and a real consumer run.
