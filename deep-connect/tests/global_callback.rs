//! The global callback serves a single client or server only, so this is the only test of its
//! process

mod common;

use std::{
    convert::Infallible,
    sync::atomic::{AtomicBool, Ordering},
    thread::{scope, sleep},
    time::Duration,
};

use common::*;
use deep_connect::{
    on_frame,
    simulation::{frame_queue, Air, SimulatedRadio, SoftwareAes, TestRandom, RSSI},
    Client, ClientState, Credentials, Delivery, MacAddress, Peer, Radio, Server,
};

const SERVER: MacAddress = [2, 0, 0, 0, 0, 2];
const CHANNEL: u8 = 6;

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

    fn wait(&mut self, _timeout_ms: u32) -> Result<(), Self::Error> {
        sleep(Duration::from_millis(1));
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }
}

/// Like the thread of the wifi driver
fn run_driver(air: &Air, is_stopped: &AtomicBool) -> Vec<Delivery> {
    let mut deliveries = vec![];
    while !is_stopped.load(Ordering::Relaxed) {
        for frame in sent_by(&air.log(), SERVER).iter().skip(deliveries.len()) {
            deliveries.push(on_frame(&frame.data, RSSI));
        }
        sleep(Duration::from_millis(1));
    }
    deliveries
}

#[test]
fn frames_reach_the_client_through_the_global_callback() {
    let air = Air::default();
    let _server = EchoServer::spawn(Server::new(
        air.radio(SERVER, CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![Peer::new(7, KEY)],
        request_buffers(1),
        frame_queue(FRAME_BUFFERS),
    ));
    let state = ClientState::uninited();
    let is_stopped = AtomicBool::new(false);
    assert_eq!(on_frame(b"nobody is registered", RSSI), Delivery::Unknown);
    let credentials = Credentials {
        network: NETWORK,
        client: 7,
        key: KEY,
    };
    let mut client = Client::new(
        CallbackRadio(air.radio(CLIENT, 1)),
        SoftwareAes,
        TestRandom,
        credentials,
        &state,
        frame_queue(4),
    );

    let (response, deliveries) = scope(|scope| {
        let driver = scope.spawn(|| run_driver(&air, &is_stopped));
        let channel = client.scan(DWELL_MS);
        let mut response = [0; 3];
        let received = client
            .send(b"abc")
            .and_then(|()| client.receive(b"abc", &mut response, TIMEOUT_MS));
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
