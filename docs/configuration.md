# Configuration

[Documentation](README.md) · [Testing](testing.md)

`koreBridge.example.ini` is a generic local template. Copy it to a private
`koreBridge.ini` and set the OpenKore endpoint and the three target ports for
the environment being tested. The sample ports are defaults, not discovered
server settings. Keep local names and account settings out of the public repo.

| Setting | Role |
| --- | --- |
| `kore` | Local OpenKore X-Kore listener |
| `kore_direct` | Connect directly to that listener |
| `login_port`, `character_port`, `map_port` | TCP targets to route |
| `native_movement` | Legacy local movement IPC; disabled by default |
| `trace_map` | Optional map metadata trace; disabled by default |
| `transport_diagnostics` | Optional byte-count events; disabled by default |
| `client_silence_seconds` | Map stream silence guard; zero disables it |

`--check-config` validates route syntax and conflicts without starting the
driver, client, or OpenKore. `--wait-kore` checks only whether the local
OpenKore listener is reachable. `--transport-only` suppresses legacy movement
IPC while retaining X-Kore transport. `--passthrough` is valid only with
`--transport-only` and forwards without attaching OpenKore; it is a transport
comparison, not an SDK validation path.

The executable loads WinDivert separately at runtime. Use a compatible DLL
and driver from the [official WinDivert distribution](https://github.com/basil00/WinDivert)
and retain its license when distributing those files. The driver may require
administrator privileges. This repository does not redistribute it.

Diagnostics report metadata, not packet payloads. Even metadata can identify
a local session, so keep generated logs private and remove identifiers before
sharing an issue or a validation summary.
