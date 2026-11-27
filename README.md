# stalkoreNetRedirect

Windows X-Kore transport for OpenKore. The standalone redirector uses WinDivert
to route selected TCP connections through an ordered, bidirectional relay. The
Stalkore SDK remains the owner of any in-process client state or native action.
This repository is an experimental source module; it does not bundle WinDivert,
a game client, the private client adapter, or captured traffic.

**Integration status:** The extracted WinDivert transport builds and passes
synthetic Windows x86 tests. X-Kore 1 supplies the packet exchange, so this
redirector does not need an SDK packet service. The current `stalkoreSdkApi`
exposes logical client state and login/UI actions, but no movement service.
No client-native action is required by this migration. No live client
acceptance has been run for this public snapshot.

```mermaid
flowchart LR
    Client[Client TCP connection] --> Divert[WinDivert redirector]
    Divert --> Bridge[Bridge and KoreLink]
    Bridge <--> Kore[OpenKore]
    Plugin[Client plugin when needed] --> API[stalkoreSdkApi]
    API --> SDK[stalkoreSdk]
    SDK --> Adapter[Private client adapter]
    Adapter --> Client
```

WinDivert owns the external network path. The existing SDK can coexist in the
client process; the redirector does not call it. If a client-native operation
becomes necessary, its plugin must consume the public SDK API and leave the
private adapter with the SDK. See [SDK integration](docs/sdk-integration.md).

## Documentation

| Guide | Purpose |
| --- | --- |
| [Architecture](docs/architecture.md) | Ownership, transport modules, and boundaries |
| [Configuration](docs/configuration.md) | Local settings and offline route validation |
| [SDK integration](docs/sdk-integration.md) | Current API, proposed consumer, and open gates |
| [Testing](docs/testing.md) | Reproducible source checks |
| [Validation](docs/validation.md) | Verified results and their limits |
| [Migration](docs/migration.md) | Source snapshot and public-history boundary |

## Build

The source has no private sibling crate dependency. Build the standalone Windows
x86 executable with Rust and the MSVC x86 toolchain:

```powershell
rustup target add i686-pc-windows-msvc
cargo test --locked --target i686-pc-windows-msvc --jobs 1
cargo build --locked --release --target i686-pc-windows-msvc --jobs 1
```

The result is `target/i686-pc-windows-msvc/release/stalkore-net-redirect.exe`.
The default `redirect` feature includes the Windows executable. The portable
transport can be checked with `--no-default-features`. Source tests and
`--check-config` do not require a client, SDK DLL, or WinDivert driver.

Runtime redirection needs a compatible WinDivert DLL and driver obtained
separately under [WinDivert's license](https://github.com/basil00/WinDivert).
An SDK consumer plugin is not part of this build.
See [configuration](docs/configuration.md) and [validation](docs/validation.md)
before interpreting an active run.

`Bridge::run` preserves captured Send/Recv order, reconnect behavior, fallback
delivery, and OpenKore settings exchange. `FrameReader` handles partial and
combined frames. The frame header is `[kind:1][payload_length:u16 LE]`;
unknown kinds are consumed by length.

[MIT license](LICENSE). WinDivert is a separate dependency with its own license.
