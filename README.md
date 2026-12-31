# esp32-deep-connect

[![CI](https://github.com/hammer90/esp32-deep-connect/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hammer90/esp32-deep-connect/actions/workflows/ci.yml)

Encrypted request/response messages over raw wifi frames, made for battery powered ESP32 clients which wake up from deep sleep, send a message and wait for the answer.
There is no scan, authentication, association or DHCP on each wake up, just one frame in each direction on the last known channel.

- `deep-connect`: the protocol, `no_std`, without dynamic memory allocation or any dependency to the hardware
- `esp32-deep-connect`: raw frames, AES accelerator and random numbers of the ESP32 based on [esp-idf-sys](https://crates.io/crates/esp-idf-sys)

## One thread per `ClientState`

The client is not made for several threads. `ClientState` contains the counter which makes each nonce unique, but its update is not atomic. **Clients in different threads must never use the same `ClientState`**: they would encrypt different messages with the same nonce, which reveals their content.

- The compiler refuses to move a `Client` to another thread, but it can't detect this mistake: the state has to be a `static` to survive in the RTC memory, and each `static` is accessible from all threads.
- Clients of the same thread can share a state one after the other, e.g. a new `Client` per wake up.
- For a second network of the same server use a [derived state](#several-instances-on-one-device) instead of sharing the one of the main network.

## Usage

Both sides need the same `NetworkId`, and each client has an id (`NonZeroU8`) and a key of its own, which are distributed once.

```rust
// client, wifi started in station mode but not connected
#[link_section = ".rtc.data"]
static STATE: ClientState = ClientState::uninited();
static FRAME_BUFFERS: [FrameBuffer; 2] = [const { FrameBuffer::new() }; 2];
static FRAMES: FrameQueue = FrameQueue::new(&FRAME_BUFFERS);

let credentials = Credentials { network, client: id, key };
let mut client = EspClient::new(EspRadio::start()?, EspAes::default(), EspRandom, credentials, &STATE, &FRAMES)?;

if !client.is_channel_known() {
    client.scan(60)?;
}
// a new request, so the late responses to earlier ones are discarded
if client.exchange(&request, &mut response, 1_000, true)?.is_none() {
    // up to the application, e.g. try again and accept the late response to the first try as well,
    // or look for the server by another scan
    client.exchange(&request, &mut response, 1_000, false)?;
}
```

```rust
// server, wifi started with an enabled station interface (also next to an access point)
static FRAME_BUFFERS: [FrameBuffer; 8] = [const { FrameBuffer::new() }; 8];
static FRAMES: FrameQueue = FrameQueue::new(&FRAME_BUFFERS);

let peers = vec![Peer::new(id, key)];
let request_buffers = vec![RequestBuffer::new()];
let mut server = EspServer::new(EspRadio::start()?, EspAes::default(), EspRandom, network, peers, request_buffers, &FRAMES)?;

if let Some(request) = server.receive(&mut buffer, 500)? {
    // ties the answer to this request, always present as long as there is a single server
    if let Some(reply_to) = request.reply_to {
        server.respond(reply_to, b"answer")?;
    }
}
```

- Each response [belongs to a request](#requests-and-their-responses), a server can't send anything on its own.
- [Several servers](#multiple-servers) can share the same clients.
- A frame carries up to 1439 bytes (`MAX_PAYLOAD_LEN`), nothing is split automatically. Longer requests and responses can be [sent in parts](#messages-in-parts).
- `scan` tries all channels and is never started by the library itself.
- All memory for received messages is [supplied by the caller](#receiving), nothing is allocated per message.
- The feature `simulation` of `deep-connect` offers an in-memory radio and a software AES for tests.

## Receiving

A received frame passes two kinds of buffers, about 1.5 kB each:

```
thread of the wifi driver             | thread calling receive
callback -> on_frame -> FrameQueue ---|--> decrypt, check -> RequestBuffer -> application
```

- `FrameQueue` with its `FrameBuffer`s keeps the frames arriving while nobody calls `receive`, e.g. because several clients send while the server is busy with another request. The wifi driver knows only a global callback, which passes each frame to `deep_connect::on_frame` and from there to the client or server it belongs to, see [below](#several-instances-on-one-device).
- `on_frame` never blocks and decrypts nothing. It only drops the frames of others and exact repetitions by the hardware of the sender, so a buffer is needed per message and not per transmission. `EspRadio` logs a warning if frames got lost because all buffers were in use.
- `RequestBuffer`s keep the authentic requests while a [secondary server](#roles) waits for the response of the primary one. A single one is sufficient without a group. Requests [in parts](#messages-in-parts) need one for each part.
- Another driver has to implement `Radio`: call `on_frame` for each received frame and wake up all threads in `Radio::wait` if it returns `Delivery::Queued`.

### Several instances on one device

Clients and servers can exist side by side, e.g. a second server for bulky messages, which must not delay the requests of the main one:

```rust
static BULK_FRAME_BUFFERS: [FrameBuffer; 2] = [const { FrameBuffer::new() }; 2];
static BULK_FRAMES: FrameQueue = FrameQueue::new(&BULK_FRAME_BUFFERS);

// in a thread of its own, also while another server is receiving
let mut server = EspServer::new(EspRadio::start()?, EspAes::default(), EspRandom, network.derived(id), peers, request_buffers, &BULK_FRAMES)?;
```

- Each one needs its own `FrameQueue` and `EspRadio`. `on_frame` splits the frames by `NetworkId` and client id, so they have to differ in at least one of them.
- `NetworkId::derived` gives both sides another network by agreeing on 16 bits. Clients use it with the same key (`Credentials::derived`), but with a state of their own (`ClientState::derived`), which takes over channel and address of the server, so there is no scan, and starts a new session, so the server asks for a [challenge](#challenge) first:

```rust
let state = STATE.derived();
let mut client = EspClient::new(EspRadio::start()?, EspAes::default(), EspRandom, credentials.derived(id), &state, &BULK_FRAMES)?;
```

- Derive the state again for each use instead of keeping it: later changes of the channel are not taken over in either direction, and it does not have to survive the deep sleep.
- All of them share a single radio: a client which scans or uses another channel interrupts the others, and the options of `EspRadio` concern the whole device.

## Frames

Ordinary non-QoS data frames without distribution system, sent with `esp_wifi_80211_tx`:

| bytes | content |
|-------|---------|
| 24    | 802.11 header: receiver, sender, `NetworkId` + client id as BSSID |
| 8     | LLC/SNAP header with the EtherType `0x88B5` (IEEE 802 local experimental) |
| 8 + 4 | random session of the sender, counter |
| 9 + n | encrypted: kind, reference (challenge or counter of the request), payload |
| 8     | authentication tag |

The BSSID is a locally administered address, so other stations and access points ignore the frames like the ones of any foreign network.
They are not marked as `Protected Frame`: the wifi driver of ESP-IDF refuses to send those (`unsupport crypto frame`).
A sniffer sees a valid data frame with an unknown EtherType and random content.

Frames are sent to the MAC address of the station interface of the last known server, so the hardware repeats them until they are acknowledged.
Without an acknowledgement a frame is sent up to 32 times, which takes about 200 ms and delays `esp_wifi_stop`.

Two options of `EspRadio` change that. Both rely on functions which are not part of the API of ESP-IDF (tested with v5.5.5):

- `with_max_transmissions` limits the repetitions, meant for clients. It concerns the whole traffic of the wifi.
- `with_acknowledgements` is meant for a [single server](#multiple-servers) which is connected to an access point: ESP-IDF limits the acknowledgements to the BSSID of this access point then, so the clients would repeat each request.
  The check of the receiver address stays active: only frames sent to the MAC address of the station interface are acknowledged, the ones between other devices and broadcasts are not.

## Exchange

These are the kinds of messages between client and server, all of them encrypted and authenticated with the key of the client:

| kind     | direction | reference                | payload                            |
|----------|-----------|--------------------------|------------------------------------|
| Hello    | to server | challenge, if any        | none                               |
| Welcome  | to client | counter of the request   | channel of the server, challenge   |
| Request  | to server | challenge, if any        | request of the application         |
| Response | to client | counter of the request   | response of the application        |
| PartialResponse | to client | counter of the request | one of several responses, a Response follows |
| FirstRequestPart, MiddleRequestPart, LastRequestPart | to server | challenge, if any | part of a longer request |

Usually only Request and Response are needed (see [below](#beacons) for the `Beacon` between several servers):

```
client                      server
  | -------- Request -------> |   on the last known channel
  | <------- Response ------- |
```

### Requests and their responses

A response always belongs to exactly one request, there are no messages initiated by the server. The connection between them is the counter of the request, which is unique within the session of the client:

```
client                                      server
  | -- Request, session S, counter 42 ----> |   receive returns the payload and a ReplyTo:
  |                                         |   client id, address, session S, counter 42
  | <- Response, reference 42 ------------- |   respond(reply_to, ..)
```

- On the server `Server::receive` returns a `ReplyTo` along with each request. It is the context of the request and has to be passed to `Server::respond`, which takes the receiver, the key and the reference of the response from it. The server itself does not remember which requests are still unanswered, so the application may answer later or in another order, or drop the `ReplyTo` to not answer at all.
- `respond` consumes the `ReplyTo`, so a request can't be answered twice by accident. See [below](#several-responses) for more than one response.
- The response is encrypted and authenticated together with the session of the client, and contains the counter as reference. So it can't be used for another client, session or request.
- On the client `Client::exchange` sends the request and waits for its response, so without a response it is unknown whether the server received the request. A lost frame is not sent again, this is up to the application.
- The timeout is close to the longest time `Client::exchange` takes, even if somebody floods the client with useless frames: nothing is decrypted anymore after it, and the frames still in the `FrameQueue` are left to the next call. `Server::receive` in contrast processes all received frames first, as a server is awake anyway.
- A response might arrive after the timeout, so during the next call of `Client::exchange`. The parameter `discard_earlier_responses` tells whether it is welcome:
  - `true` is meant for a new request: only its own response is accepted. All earlier requests are given up, also for the following calls.
  - `false` is meant for another try of the same request: the response to any request sent by this instance is accepted, unless it is given up or settled. The caller can't tell which one is answered.
  - So after calls with `false`, `true` and `false` the last one accepts the responses to the second and third request, but not to the first one.
- A response settles its request and all earlier ones, further responses to them are dropped. A [scan](#scan) leaves the requests open, only responses arriving while it is running get lost.
- `reply_to` is only missing if there are [several servers](#multiple-servers) and another one answers.

### Messages in parts

Nothing is split by the library itself, both directions have to be used explicitly, and they differ: a server needs a request as a whole before it can answer, while a client can handle each response on its own.

#### Several responses

A server can answer a request with more than one frame, e.g. to deliver bulky data in blocks: `Server::respond_partially` for all but the last one, which only borrows the `ReplyTo`, and `Server::respond` for the last one. All of them refer to the same request.

```
client                      server
  | -------- Request -------> |
  | <--- PartialResponse ---- |   Response::is_partial is set, call next_response
  | <--- PartialResponse ---- |
  | <------- Response ------- |   settles the request
```

There is neither a number nor an acknowledgement or a flow control: each response stands on its own and might get lost. The application has to recognize them by their content and ask again for the missing ones. As the client has to receive them one right after the other, its `FrameQueue` needs a buffer for each of them.

#### Request in parts

A request not fitting into a single frame is passed as several slices to `Client::exchange_parts`:

```
client                      server
  | --- FirstRequestPart ---> |   counter 42, kept in a RequestBuffer
  | --- LastRequestPart ----> |   counter 43, receive returns the joined payload
  | <------- Response ------- |   reference 43
```

- The parts are joined by the server, `Server::receive` returns them like any other request. So it does not matter whether a request was sent in parts, and replays, [challenges](#challenge) and [several servers](#multiple-servers) work the same way.
- All parts have consecutive counters, which reveals a missing one. An incomplete request is never returned to the application. There is no acknowledgement for a single part: without a response the client has to send all of them again.
- Each part needs a `RequestBuffer` until the request is complete. If all are in use, a complete request is returned early, otherwise the oldest incomplete one is dropped.
- An unknown session is only answered after the last part, the client repeats all of them with the challenge then.

### Scan

A scan is active, the client asks for its server on each channel instead of listening for something:

```
client                      server
  | -- Hello, channel 1 -->         no answer within dwell_ms
  | -- ...                          also on channel 2 to 5
  | -- Hello, channel 6 ----> |
  | <------- Welcome -------- |   channel 6, challenge
  | -------- Request -------> |   answers the challenge
  | <------- Response ------- |
```

- It starts with the last known channel, followed by the remaining ones from 1 to 13. Channels refused by the wifi driver are skipped.
- One `Hello` of 61 bytes is sent per channel. It is a broadcast, so it is neither acknowledged nor repeated by the hardware: a lost one means that the server is missed by this scan.
- The first authentic `Welcome` ends the scan, so an unsuccessful one takes the longest: about 13 * `dwell_ms`.
- The `Welcome` contains the channel of the server, because a strong signal is also received on the neighbouring channels. Channel and address of the server are kept in `ClientState`.
- Without an answer the last known channel and server are kept.
- Only a server knowing the key of the client answers. Everybody else sees a frame of an unknown network, there is no list of servers in reach.

### Challenge

A server remembers the session and the last counter of each client, but only in its RAM. A frame of another session might be from a client which lost its `ClientState`, or a recorded one which is sent again by somebody else after a restart of the server. The challenge tells them apart:

```
client                      server
  | -------- Request -------> |   unknown session: not delivered to the application
  | <------- Welcome -------- |   random challenge
  | -------- Request -------> |   same payload, next counter, answers the challenge
  | <------- Response ------- |   session is known from now on
```

1. The server picks 8 random bytes for this client and sends them encrypted within the `Welcome`.
2. The client repeats its request with these bytes as reference. This needs the key, and a recorded frame can't contain them, as they did not exist yet.
3. The server compares them, forgets the challenge and stores the new session together with its counter. From then on an increasing counter is sufficient.

`Client::exchange` does this on its own. A challenge received by a scan is answered by the next request, which saves the additional round trip.

A challenge has no timeout: the server repeats the same one until it is answered, so frames replayed by somebody else can't invalidate the challenge a client is just answering.

## Relation to the beacons of an access point

The protocol neither sends nor evaluates beacons. A server can open a regular access point (SoftAP) at the same time, both share only the radio and therefore the channel:

| | access point | deep-connect |
|---|---|---|
| found by | beacons (every 100 ms by default) and probe responses | `Welcome` as answer to a `Hello` |
| sent without any client | yes | no, the server is silent until it is asked |
| address of the server | MAC of the access point interface | MAC of the station interface |
| BSSID | MAC of the access point interface | `NetworkId` + client id |
| authentic | no, everybody can send beacons with this SSID | yes |

- The beacons continue unchanged, and stations connected to the access point do not notice the frames of this protocol besides the airtime. The access point doesn't know the clients: they are neither associated nor listed as stations and get no IP address.
- Receiving raw frames needs the promiscuous mode, which reduces the throughput of the access point and station interface of the server according to the documentation of ESP-IDF.
- The access point is optional, a server only needs an enabled station interface. A hidden SSID makes no difference either. `NetworkId::from_name` may use the SSID, but only as a name known by both sides, it is never compared with the one of a beacon.
- With a connected station interface the access point has to use the channel of that connection. Stations might be told by the beacons about such a change, the clients of this protocol are not: they get no answer and have to scan again.
- While the station interface of the server scans for the access point it wants to connect to (e.g. a router), the radio leaves the channel and requests can get lost.
- Beacons also announce buffered frames to sleeping stations. There is nothing like that here, a client has to stay awake until it received the response.

A client does not listen for beacons instead of sending a `Hello`, because it would have to stay on each channel for more than a beacon interval (> 100 ms) and still would not know whether this is the right server. An answer to a `Hello` should only take a few milliseconds (not measured yet).

## Security

- AES-256-CCM with a static key per client, 13 byte nonce and 8 byte tag like WPA2. The addresses are authenticated as well.
- The nonce consists of direction, session and counter. The session is chosen randomly after each loss of `ClientState` (or restart of the server), so a nonce is never used twice. `ClientState` must not be restored from an outdated copy or [shared between threads](#one-thread-per-clientstate).
- Requests: the server accepts only increasing counters within the known session. An unknown session has to be proven by a [challenge](#challenge) which can be used once, so a restart of either side costs one more round trip.
- Responses: bound to session and counter of the request and accepted once by the `Client` instance which sent it. A `PartialResponse` can be replayed as long as the last response to the same request is missing.
- Delayed requests: somebody who jams a request and records it at the same time can deliver it later, as long as the server did not accept a newer one of this client. So the server can't tell how old a request is, the application has to include a timestamp if that matters.
- Not covered: there is no forward secrecy, whoever knows a key can also decrypt recorded messages. Client id, length and time of the messages are visible, and jamming is always possible.

## Multiple servers

Up to 8 servers can share the same clients. They need the same `NetworkId`, the same peers, the same channel (e.g. because all of them are connected to the same router) and a common key, which is not known by the clients:

```rust
// one per client, see below
let request_buffers = peers.iter().map(|_| RequestBuffer::new()).collect();
let mut server = EspServer::new(radio, EspAes::default(), EspRandom, network, peers, request_buffers, &FRAMES)?
    .with_group(group_key, GroupConfig::default())?;

if let Some(request) = server.receive(&mut buffer, 500)? {
    store(&buffer[..request.len]);
    if let Some(reply_to) = request.reply_to {
        server.respond(reply_to, b"answer")?;
    }
}
// may change with each call of receive, e.g. to open an access point
let is_primary = server.role() == Role::Primary;
```

All of them receive each request, no matter to which address it was sent, but only the primary one answers. They depend on the repetitions of a request to receive it reliably, so do not use `EspRadio::with_acknowledgements` in a group. The clients are not aware of the other servers: they accept the response of each server knowing their key and send the next request to the one which answered.
The client id 0 is reserved for the frames between the servers, so the id of a client is a `NonZeroU8`.

### Timing

`GroupConfig` contains all durations used by a group, the following sections mention its default values. All servers of a group should use the same ones:

| field                 | default | meaning |
|-----------------------|---------|---------|
| `beacon_interval_ms`  | 1000    | time between two [beacons](#beacons) |
| `primary_timeout_ms`  | 10000   | a server not heard for this time is gone, the primary one is replaced |
| `election_stagger_ms` | 2000    | added to `primary_timeout_ms` for each server with a lower address, longer than `beacon_interval_ms` |
| `takeover_delay_ms`   | 300     | time of the primary server for its response before another one answers |
| `takeover_stagger_ms` | 100     | added to `takeover_delay_ms` for each server with a lower address |

`with_group` returns an error if `beacon_interval_ms` is not shorter than `primary_timeout_ms`.
The client has to wait longer for a response than `takeover_delay_ms`, see the `timeout_ms` of `Client::exchange`.

### Beacons

Each server broadcasts an encrypted `Beacon` per second (and before each challenge) with

- its role and for how long it is the primary server
- the [announcement](#announcements) of the application, if any
- a random challenge of its own and the last ones of the other servers. The beacons of a server are trusted as soon as it repeated the challenge of the receiver, so recorded ones are ignored.
- the last session, counter and pending challenge of up to 16 clients, further clients follow with the next beacon

So a client has to answer the challenge of the primary server only, the other ones know it as well. A server which starts late or again learns the sessions within a few seconds.
There is no transfer of missed requests: what a server did not receive on its own is lost for this server. An application which needs them has to exchange them by other means, see below.
All servers of a group need the same version of this library, the format of the beacons is not negotiated.

### Announcements

The servers can tell each other up to 32 bytes (`MAX_ANNOUNCEMENT_LEN`) which are not interpreted by the library, e.g. an IP address for everything too bulky for raw frames. So the application does not need a list of all servers:

```rust
server.announce(&address)?;
// up to date as long as receive is called regularly
let primary = server.other_servers().find(|other| other.role == Role::Primary);
if let Some(primary) = primary {
    connect(primary.announcement);
}
```

- An announcement is part of each beacon, so it arrives within a second or two and can be replaced at any time. There is no confirmation.
- `other_servers` returns the ones heard within the last 10 s, together with their address, role and announcement (empty if there is none). Like the rest of a beacon it is encrypted and only accepted from a proven session.

### Roles

- A server starts as secondary one and becomes the primary one if it does not hear any for 10 s. If there are several candidates, the one with the lowest address is the first, the next ones wait 2 s longer each.
- A restarted server therefore stays a secondary one if another one took over in the meantime.
- Two primary servers are possible for a while, e.g. if they were on different channels. As soon as they hear each other the one with the shorter time in this role (counted up to 60 beacons) gives way, the address only decides a draw. Both answer the clients in the meantime.
- Servers which were separated also exchange their sessions as soon as they hear each other: the state of the server which saw more sessions of a client wins, but the highest counter is kept if both know the same session. With three or more separated servers the counter might get lost if another session wins in between, then a recorded request can be delivered once more.
- A secondary server waits for the response of the primary one before it returns a request. If there is none within 300 ms (100 ms more for each server with a lower address) it returns the request with a `reply_to`, so clients are answered in the first seconds after a crash too. This needs a known session: scans and challenges are left to the primary server.
- Requests of several clients wait side by side, each one with its own time limit. As the primary server answers one after the other, each of its responses restarts the limit of the remaining ones.
- Each waiting request occupies one of the `RequestBuffer`s passed to `Server::new`, so one per client is recommended. If all of them are in use, the oldest request is returned without a `reply_to`, receiving another one is more important.

`receive` has to be called regularly, a primary server which is blocked for more than 10 s is replaced.

## Tests

```
cd deep-connect && cargo test
```

The ESP32 part has no automated tests. It is in use with a single server, a group of servers is only tested in the simulation so far.
