# Changelog

All notable changes to `turn-server`. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [5.0.0-alpha.3] - 2026-12-17

Same code as 5.0.0-alpha.2, released again because the v5.0.0-alpha.2 GitHub release was published without its binaries.

### Fixed

- The release workflow creates the GitHub release as a draft and publishes it only after the binaries are attached; with immutable releases enabled, the old order published first and then failed to upload them.

## [5.0.0-alpha.2] - 2026-12-15

Fixes from testing 5.0.0-alpha.1 with real WebRTC clients: libwebrtc calls no longer drop about an hour in, the relay queue can be sized for high-bitrate video, and the FINGERPRINT check is cheap again on x86_64.

### Added

- `server.relay-queue-size`: packets queued for one connection before relayed ones are dropped as `switch-queue-full`, 1 to 4096, default 32. 1080p video above about 6 Mbps overflowed the fixed 32 of 5.0.0-alpha.1, on UDP as well as TCP.

### Changed

- BREAKING: both variants of the public `Session` enum gained a `previous_nonce` field; code that builds them or matches them without `..` has to add it.
- `crc32fast` 1.5.0 → 1.5.6. On x86_64, 1.5.0 computed the CRC of any input under 128 bytes, which is nearly every STUN message, with a lookup table, so the FINGERPRINT check took about 50–100 ns; 1.5.6 uses PCLMULQDQ there, about 5–13 ns.

### Fixed

- An Allocate whose REQUESTED-ADDRESS-FAMILY is neither IPv4 nor IPv6 is answered with 440. It used to be read as absent and given an IPv4 relay.
- A request that carries the nonce the last rotation replaced is answered with 438 and the current nonce, not 401 as in 5.0.0-alpha.1. libwebrtc sends CreatePermission and ChannelBind with one nonce and failed the call on the 401, about an hour in. Such a request now counts as `stale-nonce` in `auth_failures` and as 438 in `error_responses`, not as `invalid-nonce` and 401. Only the last replaced nonce is remembered, and a session the server removed meanwhile starts over without it; its allocation is gone by then anyway.

## [5.0.0-alpha.1] - 2026-12-13

Brings the server in line with RFC 8489 (STUN) and RFC 8656 (TURN) and bounds the state an unauthenticated client can make it hold. Every behaviour that can cut off a client that works today is behind a setting that is off by default.

### Added

- `server.max-lifetime`: longest allocation lifetime granted on Allocate and Refresh, 600 to 3600 s, default 3600. Other values fail at startup.
- `server.max-allocations-per-user`, `server.max-allocations-per-ip`: live allocation quotas, answered with 486. Default `0`, no limit.
- `server.strict-allocate-mismatch`: answer a repeated Allocate with a new transaction ID with 437, as RFC 8656 requires. Default off.
- `server.max-unauthenticated-udp-sources`: cap on UDP sources per interface that have not authenticated. Default `0`, no limit.
- `server.drain-timeout`: on SIGTERM or SIGINT the server refuses new allocations with 508 and waits this many seconds for running ones before it stops. A second signal stops it at once. Default `0`.
- `SIGHUP` loads the certificates of the TCP interfaces again; a certificate that fails to load is logged and the old one stays. `turn-server.service` gets `ExecReload`.
- `hooks.unknown-user-ttl`, `hooks.max-lookups-per-ip`: keep usernames the hook service refused with `NOT_FOUND`, and floods of lookups from one address, off the `GetPassword` backend. Default `0`, off.
- `auth.static-auth-secret-expiry`: refuse an Allocate whose TURN REST username timestamp has passed. Default off.
- Prometheus counters `auth_failures{reason}`, `error_responses{code}` and `dropped_packets{reason}`.
- Prometheus: `dropped_packets` also counts the packets lost to a full UDP source queue, a relayed datagram over 65507 bytes, and a full or missing queue of a connection; `active_allocations{transport,interface}`, `tls_handshakes{result}`, `tls_certificate_not_after_seconds{interface}` and `tls_certificate_reloads{result}`. Connection queues hold at most 32 packets. The server logs the days left of a certificate when it loads one.
- `log.stats-interval`: every this many seconds the server logs a `stats` line with its gauges and the change of its counters since the previous line, under the exporter's names, so the figures can be read from the log without a `[prometheus]` section. Logged at `info`. Default `0`, no lines.
- Library: `ServiceHandler::{on_auth_failure, on_error_response, max_lifetime, draining, alternate_password}` (all with defaults), `AuthFailure`, `Control` and `start_server_with`, `codec::crypto::opaque_string`.
- `fuzz/`: cargo-fuzz targets for the decoder, the router and TCP framing, and a CI workflow that runs them.

### Changed

- A static password or realm that is not ASCII is accepted with the key of its raw bytes, which is what browsers compute, and with the key of its RFC 8265 OpaqueString form (non-ASCII spaces to a space, then NFC).
- Authentication follows RFC 8489: REALM and NONCE checks, 438 for a stale nonce, 401 for an invalid nonce or missing/wrong MESSAGE-INTEGRITY, 441 for a wrong credential, and signed error responses. MESSAGE-INTEGRITY-SHA256 is real HMAC-SHA256, with SHA-256 password negotiation.
- Permissions are keyed by peer IP address, not by address and port.
- An allocation lives by its LIFETIME; only idle connections are reaped.
- Unknown comprehension-required attributes are answered with 420, FINGERPRINT is checked, RFC 3489 clients are served, and reserved bytes are ignored.
- Allocate and relaying follow RFC 8656: replay of a request, UDP relay, 442 and 508, bounded queues, frames up to 64 KiB, and the relayed address.
- The Prometheus exporter is optional: when it cannot start (the address is taken, a certificate cannot be read) the error is logged and the server runs without it. It used to exit.
- BREAKING: `ServerOptions` gained `max_unauthenticated` and `reload`, the public `SessionManager` permission/channel/relay methods changed, and the old channel/port relay lookup methods were removed. The crate now uses the `5.0` preview series.
- The authenticated request fast path uses one session-registry read lock: valid cached credentials and nonces do not write session state.
- ChannelData relay uses one session registry lock for sessions and relay-port ownership.

### Fixed

- The documentation and the example file gave `127.0.0.1:9090` as the default of `prometheus.listen`; the default has always been `127.0.0.1:9184`, and the documentation says so now.
- The `allocated` gauge went below the real number of allocations: it was decreased for every session that ended, also for one that never allocated. It now follows the allocations the server holds, and it is kept without the `api` feature too.
- `idle-timeout` of an interface, the spelling the documentation and the example file use, was ignored (the default 20 was used) because only `idle_timeout` was read. Both spellings are read now, so a file that has `idle-timeout = N` starts to act on N after the upgrade.
- TCP accept pauses and retries when the process runs out of file descriptors instead of ending the listener; UDP and pooled buffer handling is hardened.
- The decoder rejects unpadded or truncated attributes and truncated PASSWORD-ALGORITHM parameters, and an empty CHANNEL-NUMBER is read without a panic; the tests fuzz it with random bytes.
- ChannelData relay, and a 403 for peers outside the allowed addresses.
