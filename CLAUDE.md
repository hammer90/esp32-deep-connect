# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Repository layout

Two independent crates, there is no cargo workspace. Run cargo inside the directory of the crate:

- `deep-connect`: the whole protocol, `no_std` and without allocation, runs and is tested on the host
- `esp32-deep-connect`: implements the traits of `deep-connect/src/hal.rs` with `esp-idf-sys`, needs the `esp` toolchain and has no automated tests

Logic belongs into `deep-connect` whenever possible, because only this part is tested. `Cargo.lock` is not committed.

## Commands

In `deep-connect`:

```
cargo test
cargo test --test group                                      # one file of tests/
cargo test --test group single_server_becomes_primary        # one integration test
cargo test --lib queue::test                                 # unit tests of one module
cargo clippy --all-targets
cargo check                                                  # the only one which builds as no_std
```

The tests enable the feature `simulation`, which turns off `no_std`. So `cargo test` does not notice a use of `std`, run `cargo check` as well.

In `esp32-deep-connect` (the target `xtensa-esp32-espidf` is the default, the first build includes ESP-IDF v5.5.5):

```
cargo clippy
```

`esp-idf-sys` 0.39.0 does not compile with `libc` 0.2.192 (``cannot find value `flock` in crate `libc` ``). As `Cargo.lock` is not committed, a fresh checkout or `cargo update` needs this until there is a fixed release (`rustix` 1.1.7 requires the newer `libc`):

```
cargo update -p rustix@1.1.7 --precise 1.1.6
cargo update -p libc --precise 0.2.191
```

## Architecture

The README describes the frame format, the exchange, the security properties and the roles of several servers. It is the specification of the protocol, so keep it up to date with each change of the behaviour.

### Path of a received frame

1. The callback of the wifi driver calls `on_frame` (`queue.rs`), which walks through a global linked list of all registered `FrameQueue`s. It runs in the thread of the driver: no blocking, no decryption.
2. `FrameQueue::push_if_matching` applies the `ReceiveFilter` (network, client id), drops repetitions by the hardware and copies the frame to a `FrameBuffer`. This is a lock-free queue with a single producer and a single consumer.
3. `Transport::receive` (`transport.rs`), shared by `Client` and `Server`, takes frames out of its `Inbox`, asks the caller for the `Context` (key, direction, session of the client) and returns only authentic ones.
4. `Client` settles the pending request. `Server` checks the freshness with `PeerState::check` (`peer.rs`), answers scans and unproven sessions with a `Welcome` on its own and stores fresh requests in `PendingRequests` (`pending.rs`).

`Server::receive` is also the only place where the work of a group is done (beacons, election, taking over unanswered requests), there is no background thread. `group.rs` contains this state machine without any access to the radio, the current time is always passed in.

### Invariants

- A nonce consists of direction, session and counter and must never be used twice with the same key. Each frame has to use the next `Sequence`, and `Client` stores it in `ClientState` before sending. This is not atomic: `Client` is not `Send`, and clients in different threads must not share a `ClientState`. A derived network gets its own by `ClientState::derived`.
- `ClientState` lives in the RTC memory and `FrameQueue` in a `static`. Both consist of atomics with a `const` constructor.
- `PeerState::merge` must not depend on the order, otherwise the servers of a group end up with different states. It never lowers the counter of a session, but forgets it if the other server knows another session with a higher generation. So the result for three or more servers which were separated can still depend on the order.
- `unsafe` is denied in `deep-connect`, the only exception is `load_registered` in `queue.rs`.
- `FrameBuffer` accesses its data by index on purpose, iterators are much slower on Xtensa with `opt-level = "z"`.
- `esp32-deep-connect/src/radio.rs` uses functions of ESP-IDF which are not declared in any header. They are only needed by the optional `with_...` methods of `EspRadio` and tested with v5.5.5.

### Tests

Clients and servers are not updated at the same moment, so the content of the frames is pinned by unit tests with literal bytes (`frame.rs`, `peer.rs`, `beacon_format` in `group.rs`). Both sides of the simulation always run the same version and do not notice a breaking change. Extend these tests with each addition to the frames; if one of them has to be changed, the change is a breaking one.

`simulation.rs` offers `Air`, the medium shared by all `SimulatedRadio`s: it can lose, repeat, record and inject frames. `Air::accelerated` lets the time pass faster, so tests of a group do not wait for the real timeouts of several seconds. `tests/common/mod.rs` contains the `EchoServer`, which runs a server in a thread of its own.

`tests/global_callback.rs` is the only one using the real `on_frame`. Its list of queues is global, so each test there needs a `NetworkId` of its own.
