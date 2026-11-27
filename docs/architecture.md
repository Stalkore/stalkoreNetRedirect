# Architecture

[Documentation](README.md) · [SDK integration](sdk-integration.md)

```mermaid
flowchart LR
    Client[Client TCP] <--> WinDivert[WinDivert route]
    WinDivert <--> Relay[External relay]
    Relay <--> Bridge[Bridge and KoreLink]
    Bridge <--> Kore[OpenKore]
    Plugin[Client plugin when needed] -.-> API[stalkoreSdkApi]
    API --> SDK[stalkoreSdk]
    SDK --> Adapter[Private client adapter]
    Adapter --> Client
```

The Windows executable owns route parsing, TCP listeners, connection ownership,
and WinDivert packet reflection. The relay supplies `GameClient` to `Bridge`.
`Bridge` preserves Send/Recv order, reconnect, and fallback delivery when the
OpenKore peer is unavailable. `KoreLink` owns framed TCP exchange;
`FrameReader` accumulates partial and combined frames. Settings and command
modules retain the existing local control contracts.

| Path | Responsibility |
| --- | --- |
| `src/redirect/` | External Windows routing and TCP relay |
| `src/bridge.rs`, `src/link.rs` | Ordered X-Kore exchange and reconnect |
| `src/frame.rs`, `src/reader.rs` | Framing and stream accumulation |
| `src/settings/`, `src/command.rs` | Local settings and commands |
| `src/native_move.rs` | Optional legacy local movement IPC; not an SDK service |

The external path does not require an SDK packet service or plugin. The public
SDK API is the interface for any later plugin that observes client state or
requests native actions. The SDK owns one private adapter and UI-thread
dispatcher. An external process cannot call its process-local service table
directly; an in-process plugin and a bounded local communication contract
would be needed if the relay ever requested an SDK-owned action.

`native_movement` is disabled in the example configuration. Its existing local
IPC contract remains in the extracted source for compatibility, but it is not
an SDK integration and has no new live validation in this repository. The
transport's captured-frame channel remains unbounded, matching the source
behavior. Memory bounds under sustained traffic remain an open operational
gate, independent of the SDK work.
