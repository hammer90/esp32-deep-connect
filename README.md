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

## Security

- AES-256-CCM with a static key per client, 13 byte nonce and 8 byte tag like WPA2. The addresses are authenticated as well.
- The nonce consists of direction, session and counter. The session is chosen randomly after each loss of `ClientState` (or restart of the server), so a nonce is never used twice. `ClientState` must not be restored from an outdated copy.
- Requests: the server accepts only increasing counters within the known session. For an unknown session it answers with a random challenge which can be used once, and the client repeats the request together with it. So a restart of either side costs one more round trip.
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
