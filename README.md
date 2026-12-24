# esp32-deep-connect

Encrypted request/response messages over raw wifi frames, made for battery powered ESP32 clients which wake up from deep sleep, send a message and wait for the answer.
There is no scan, authentication, association or DHCP on each wake up, just one frame in each direction on the last known channel.

- `deep-connect`: the protocol, `no_std` and without any dependency to the hardware
- `esp32-deep-connect`: raw frames, AES accelerator and random numbers of the ESP32 based on [esp-idf-sys](https://crates.io/crates/esp-idf-sys)

## Usage

Both sides need the same `NetworkId`, and each client has an id and a key of its own, which are distributed once.

```rust
// client, wifi started in station mode but not connected
#[link_section = ".rtc.data"]
static STATE: ClientState = ClientState::uninited();

let filter = ReceiveFilter { network, client: Some(id) };
let credentials = Credentials { network, client: id, key };
let mut client = EspClient::new(EspRadio::start(filter)?, EspAes::default(), EspRandom, credentials, &STATE);

if !client.is_channel_known() {
    client.scan(60)?;
}
client.send(&request)?;
if client.receive(&request, &mut response, 1_000)?.is_none() {
    // up to the application, e.g. scan and try again
}
```

```rust
// server, wifi started with an enabled station interface (also next to an access point)
let filter = ReceiveFilter { network, client: None };
let peers = vec![Peer::new(id, key)];
let mut server = EspServer::new(EspRadio::start(filter)?, EspAes::default(), EspRandom, network, peers);

if let Some(request) = server.receive(&mut buffer, 500)? {
    server.respond(request.reply_to, b"answer")?;
}
```

- A message has to fit into a single frame (`MAX_PAYLOAD_LEN`, 1439 bytes), it is never split.
- `scan` tries all channels and is never started by the library itself.
- The feature `simulation` of `deep-connect` offers an in-memory radio and a software AES for tests.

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

Frames are sent to the MAC address of the station interface of the last known server, so the hardware should acknowledge and repeat them.

## Exchange

There are four kinds of messages, all of them encrypted and authenticated with the key of the client:

| kind     | direction | reference                | payload                            |
|----------|-----------|--------------------------|------------------------------------|
| Hello    | to server | challenge, if any        | none                               |
| Welcome  | to client | counter of the request   | channel of the server, challenge   |
| Request  | to server | challenge, if any        | request of the application         |
| Response | to client | counter of the request   | response of the application        |

Usually only the last two are needed:

```
client                      server
  | -------- Request -------> |   on the last known channel
  | <------- Response ------- |
```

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

`Client::receive` does this on its own. A challenge received by a scan is answered by the next request, which saves the additional round trip.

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
- The nonce consists of direction, session and counter. The session is chosen randomly after each loss of `ClientState` (or restart of the server), so a nonce is never used twice. `ClientState` must not be restored from an outdated copy.
- Requests: the server accepts only increasing counters within the known session. An unknown session has to be proven by a [challenge](#challenge) which can be used once, so a restart of either side costs one more round trip.
- Responses: bound to session and counter of the request and accepted once by the `Client` instance which sent it.
- Not covered: there is no forward secrecy, whoever knows a key can also decrypt recorded messages. Client id, length and time of the messages are visible, and jamming is always possible.

## Multiple servers

Nothing is negotiated, so each server knowing the keys can decrypt all requests, also the ones addressed to another server.
What is still missing: a client answers the challenge of one server per request only, so a second server would keep asking for a proof.

## Tests

```
cd deep-connect && cargo test
```

The ESP32 part is only tested by the compiler so far, not on real hardware.
