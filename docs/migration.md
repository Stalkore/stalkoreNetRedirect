# Migration from koreNetRedirect

[Documentation](README.md) · [SDK integration](sdk-integration.md)

The private source checkout remains intact. This Stalkore checkout starts
from a curated source snapshot and a fresh public Git history. It does not
publish private commits, client evidence, or runtime binaries.

The source depended on private `koreControl` and `korewire` path crates.
Only the command, settings, and frame modules needed by this package were
included here, removing those private build dependencies. The Windows
WinDivert redirector, external executable, route configuration, and optional
legacy movement IPC are retained. The package and executable are now named
`stalkore-net-redirect`.

This extraction is the WinDivert path alongside the Stalkore SDK ownership
model. X-Kore 1 supplies the packet exchange; no SDK operation is required
for this migration. No SDK plugin or native movement service has been
implemented in this public snapshot. The historical external run in the
private source is a comparator, not validation of this migration. Source
tests and real-client acceptance are separate results.
