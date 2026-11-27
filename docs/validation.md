# Validation record

[Documentation](README.md) · [Testing](testing.md)

## Public source snapshot

The curated snapshot came from the private `koreNetRedirect` source.
It includes the external WinDivert path and the portable transport, with
the needed framing and settings modules in this package. The new history
contains no private-source commit ancestry.

On the local Windows host, formatting, host tests, Windows x86 default and
core-only tests, Windows x86 all-target Clippy with warnings denied, and a
release build passed after restoring the external path. The release binary
accepted the generic example through `--transport-only --check-config`.
Tests used synthetic local peers and an offline configuration subprocess.
They do not load WinDivert, start a client, or call an SDK service. The first
public [CI run](https://github.com/Stalkore/stalkoreNetRedirect/actions/runs/46031623402)
passed on 2026-11-27: the main job completed formatting, tests, and Clippy;
the Windows x86 job completed tests, Clippy, and a release build. A live run
of the new snapshot is still pending.

A source-only scan found no embedded private keys, secret assignments, personal
workspace paths, email addresses, or non-loopback IPv4 literals in the files
prepared for the public repository. This scan cannot establish that runtime
logs or externally supplied configuration are safe to publish.

## Historical comparator

The private source documented a bounded client run on 2026-11-17 with AI off.
It reached a map and recorded equal byte totals at two relay boundaries.
Equal totals do not establish byte-for-byte identity. The private reports
remain outside this repository. That run did not validate the new package,
an SDK consumer plugin, or SDK-owned native movement.

## Open gates

- Run a fresh controlled client session with continuous Send/Recv and reconnect.
- Resolve bounded traffic ownership before claiming sustained runtime support.
- If an SDK-native operation is later requested, specify and validate its
  service contract separately from the external transport.
