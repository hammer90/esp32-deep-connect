//! The global callback is shared by all tests of this process, so each one needs its own network

mod common;

use std::{
    convert::Infallible,
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
    thread::{scope, sleep},
    time::Duration,
};

use common::*;
use deep_connect::{
    on_frame,
    simulation::{frame_queue, Air, SimulatedRadio, SoftwareAes, TestRandom, RSSI},
    Client, ClientState, Credentials, Delivery, FrameQueue, MacAddress, NetworkId, Peer, Radio,
    Server, MAX_PAYLOAD_LEN,
};

const SERVER: MacAddress = [2, 0, 0, 0, 0, 2];
const CHANNEL: u8 = 6;
const RECEIVER: Range<usize> = 4..10;
const BSSID: Range<usize> = 16..22;
const SESSION: Range<usize> = 32..40;

/// Receives like the hardware, so by a callback which knows nothing about the client
struct CallbackRadio(SimulatedRadio);

impl Radio for CallbackRadio {
    type Error = Infallible;

    fn address(&self) -> MacAddress {
        self.0.address()
    }

    fn channel(&self) -> Result<u8, Self::Error> {
        self.0.channel()
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), Self::Error> {
        self.0.set_channel(channel)
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        self.0.send(frame)
    }

    fn wait(&mut self, _frames: &FrameQueue, _timeout_ms: u32) -> Result<(), Self::Error> {
        sleep(Duration::from_millis(1));
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }
}

/// Like the thread of the wifi driver
fn run_driver(air: &Air, sender: MacAddress, is_stopped: &AtomicBool) -> Vec<Delivery> {
    let mut deliveries = vec![];
    while !is_stopped.load(Ordering::Relaxed) {
        for frame in sent_by(&air.log(), sender).iter().skip(deliveries.len()) {
            deliveries.push(on_frame(&frame.data, RSSI));
        }
        sleep(Duration::from_millis(1));
    }
    deliveries
}

#[test]
fn frames_reach_the_client_through_the_global_callback() {
    let air = Air::default();
    let _server = EchoServer::spawn(
        Server::new(
            air.radio(SERVER, CHANNEL),
            SoftwareAes,
            TestRandom,
            NETWORK,
            vec![Peer::new(CLIENT_ID, KEY)],
            request_buffers(1),
            frame_queue(FRAME_BUFFERS),
        )
        .unwrap(),
    );
    let state = ClientState::uninited();
    let is_stopped = AtomicBool::new(false);
    assert_eq!(on_frame(b"nobody is registered", RSSI), Delivery::Unknown);
    let credentials = Credentials {
        network: NETWORK,
        client: CLIENT_ID,
        key: KEY,
    };
    let mut client = Client::new(
        CallbackRadio(air.radio(CLIENT, 1)),
        SoftwareAes,
        TestRandom,
        credentials,
        &state,
        frame_queue(4),
    )
    .unwrap();

    let (response, deliveries) = scope(|scope| {
        let driver = scope.spawn(|| run_driver(&air, SERVER, &is_stopped));
        let channel = client.scan(DWELL_MS);
        let mut response = [0; 3];
        let received = client.exchange(b"abc", &mut response, TIMEOUT_MS, true);
        is_stopped.store(true, Ordering::Relaxed);
        assert_eq!(channel, Ok(Some(CHANNEL)));
        assert!(received.unwrap().is_some());
        (response, driver.join().unwrap())
    });

    assert_eq!(&response, b"cba");
    assert_eq!(deliveries, [Delivery::Queued, Delivery::Queued]);
    let last_frame = sent_by(&air.log(), SERVER).pop().unwrap().data;
    assert_eq!(on_frame(&last_frame, RSSI), Delivery::Repeated);
    drop(client);
    assert_eq!(on_frame(&last_frame, RSSI), Delivery::Unknown);
}

/// Answers `requests` requests with the given response
fn serve(air: &Air, network: NetworkId, requests: usize, response: &[u8]) -> Vec<Vec<u8>> {
    let mut server = Server::new(
        CallbackRadio(air.radio(SERVER, CHANNEL)),
        SoftwareAes,
        TestRandom,
        network,
        [Peer::new(CLIENT_ID, KEY)],
        request_buffers(1),
        frame_queue(4),
    )
    .unwrap();
    let mut buffer = [0; MAX_PAYLOAD_LEN];
    (0..requests)
        .map(|_| {
            let request = server.receive(&mut buffer, 10_000).unwrap().unwrap();
            server.respond(request.reply_to.unwrap(), response).unwrap();
            buffer[..request.len].to_vec()
        })
        .collect()
}

fn exchange(air: &Air, network: NetworkId, state: &ClientState, request: &[u8]) -> Vec<u8> {
    let credentials = Credentials {
        network,
        client: CLIENT_ID,
        key: KEY,
    };
    let mut client = Client::new(
        air.radio(CLIENT, 1),
        SoftwareAes,
        TestRandom,
        credentials,
        state,
        frame_queue(4),
    )
    .unwrap();
    if !client.is_channel_known() {
        while client.scan(DWELL_MS).unwrap().is_none() {}
    }
    exchange_within(&mut client, &[request], 5_000).unwrap()
}

#[test]
fn servers_of_different_networks_share_the_global_callback() {
    let main = NetworkId::from_name("two servers");
    let derived = main.derived(0x1234);
    let air = Air::default();
    let state = ClientState::uninited();
    let is_stopped = AtomicBool::new(false);

    let (main_requests, derived_requests) = scope(|scope| {
        let main_server = scope.spawn(|| serve(&air, main, 2, b"main"));
        let derived_server = scope.spawn(|| serve(&air, derived, 1, b"derived"));
        scope.spawn(|| run_driver(&air, CLIENT, &is_stopped));

        assert_eq!(exchange(&air, main, &state, b"1"), b"main");
        assert_eq!(exchange(&air, derived, &state.derived(), b"2"), b"derived");
        assert_eq!(exchange(&air, main, &state, b"3"), b"main");

        let requests = (main_server.join().unwrap(), derived_server.join().unwrap());
        is_stopped.store(true, Ordering::Relaxed);
        requests
    });

    assert_eq!(main_requests, [b"1", b"3"]);
    assert_eq!(derived_requests, [b"2"]);
    let frames = sent_by(&air.log(), CLIENT);
    let (main_frames, derived_frames): (Vec<_>, Vec<_>) = frames
        .iter()
        .map(|frame| frame.data.as_slice())
        .partition(|frame| frame[BSSID].starts_with(main.as_bytes()));
    assert!(derived_frames.iter().all(|frame| frame[RECEIVER] == SERVER));
    let main_session = &main_frames[0][SESSION];
    assert!(main_frames
        .iter()
        .all(|frame| &frame[SESSION] == main_session));
    assert!(derived_frames
        .iter()
        .all(|frame| &frame[SESSION] != main_session));
}
