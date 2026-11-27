# SDK boundary

[Documentation](README.md) · [Architecture](architecture.md)

## Current contract

WinDivert provides the external packet path, and X-Kore 1 exchanges packets
with OpenKore. The published `stalkoreSdkApi`
provides a client snapshot and guarded login/UI actions, plus scheduler,
presentation, frame-pacing, and process-memory services. It does not provide
packet delivery or movement. The current redirector has no SDK API dependency
and no in-process consumer plugin. Its optional `KMV1` movement IPC targets a
legacy local handler, not a Stalkore SDK service.

No SDK service is needed for this migration's packet transport. The optional
legacy movement path is disabled in the example configuration; it is not an
SDK-backed action or evidence of one. We will add an SDK consumer only when
there is a concrete client-native operation that X-Kore cannot supply.

The SDK owns the private client adapter and one UI-thread dispatcher. Statically
linking that adapter into a second DLL would create independent native state.
Any later client plugin must consume only the public, versioned SDK service
tables. An external executable cannot call them across the process boundary;
any request path needs explicit identity, lifetime, and failure rules.

## Gates if a native operation is needed later

1. Specify the client-native operation. A status-only consumer can
   use the existing `ClientSnapshotV1` service. Native movement needs a new
   reviewed public service and a supported private-adapter implementation.
2. For any new service, establish exact client-build support, thread affinity,
   request outcome, cancellation, and reconnect behavior in the private adapter.
   Unsupported builds must fail explicitly.
3. Implement an in-process plugin against a pinned public `stalkoreSdkApi`
   revision. Keep external WinDivert routing independent of SDK startup. If
   the relay requests actions, bind each request to the correct client process
   and session; reject stale requests.
4. Test the service with a mock provider, the local request boundary, process
   restarts, rejection, timeout, and client disconnect. Then validate the exact
   client and SDK builds in a real session with continuous transport operation.

The existing WinDivert path and its regression tests must remain available
through any later SDK work. A successful build or route check is not live
transport evidence; a client window is not evidence that an SDK action works.
