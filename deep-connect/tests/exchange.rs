use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

use deep_connect::{
    simulation::{Air, AirFrame, SimulatedRadio, SoftwareAes, TestRandom, RSSI},
    Client, ClientState, Credentials, Error, Key, MacAddress, NetworkId, Peer, Server,
    MAX_PAYLOAD_LEN,
};

const NETWORK: NetworkId = NetworkId::from_name("test");
const KEY: Key = Key::new([1; 32]);
const CLIENT: MacAddress = [2, 0, 0, 0, 0, 1];
const SERVER: MacAddress = [2, 0, 0, 0, 0, 2];
const SERVER_CHANNEL: u8 = 6;
const TIMEOUT_MS: u32 = 300;
const DWELL_MS: u32 = 30;

type TestClient<'s> = Client<'s, SimulatedRadio, SoftwareAes, TestRandom>;

/// Answers each request with the same bytes in reverse order
struct EchoServer {
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    handle: Option<JoinHandle<()>>,
}

impl EchoServer {
    fn start(air: &Air) -> Self {
        Self::start_with_key(air, KEY)
    }

    fn start_with_key(air: &Air, key: Key) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(vec![]));
        let mut server = Server::new(
            air.radio(SERVER, SERVER_CHANNEL),
            SoftwareAes,
            TestRandom,
            NETWORK,
            vec![Peer::new(6, Key::new([6; 32])), Peer::new(7, key)],
        );
        let is_stopped = stop.clone();
        let received = requests.clone();
        let handle = thread::spawn(move || {
            let mut buffer = [0; MAX_PAYLOAD_LEN];
            while !is_stopped.load(Ordering::Relaxed) {
                if let Some(request) = server.receive(&mut buffer, 5).unwrap() {
                    assert_eq!(request.client, 7);
                    assert_eq!(request.rssi, RSSI);
                    let mut data = buffer[..request.len].to_vec();
                    received.lock().unwrap().push(data.clone());
                    data.reverse();
                    server.respond(request.reply_to, &data).unwrap();
                }
            }
        });
        Self {
            stop,
            requests,
            handle: Some(handle),
        }
    }

    fn stop(mut self) -> Vec<Vec<u8>> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().unwrap().join().unwrap();
        let requests = self.requests.lock().unwrap();
        requests.clone()
    }
}

fn wake_up<'s>(air: &Air, state: &'s ClientState) -> TestClient<'s> {
    let credentials = Credentials {
        network: NETWORK,
        client: 7,
        key: KEY,
    };
    Client::new(
        air.radio(CLIENT, 1),
        SoftwareAes,
        TestRandom,
        credentials,
        state,
    )
}

fn receive(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    let mut buffer = [0; MAX_PAYLOAD_LEN];
    client
        .receive(request, &mut buffer, TIMEOUT_MS)
        .unwrap()
        .map(|response| {
            assert_eq!(response.rssi, RSSI);
            buffer[..response.len].to_vec()
        })
}

fn exchange(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    client.send(request).unwrap();
    receive(client, request)
}

fn connected_state(air: &Air) -> ClientState {
    let state = ClientState::uninited();
    let mut client = wake_up(air, &state);
    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));
    assert_eq!(exchange(&mut client, b"first"), Some(b"tsrif".to_vec()));
    state
}

fn inject_all(air: &Air, frames: &[AirFrame]) {
    for frame in frames {
        air.inject(SERVER_CHANNEL, &frame.data);
    }
}

fn sent_by(frames: &[AirFrame], sender: MacAddress) -> Vec<AirFrame> {
    frames
        .iter()
        .filter(|frame| frame.sender == sender)
        .cloned()
        .collect()
}

#[test]
fn channel_is_unknown_without_scan() {
    let air = Air::default();
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);

    assert!(!client.is_channel_known());
    assert_eq!(client.send(b"request"), Err(Error::UnknownChannel));
    assert!(air.log().is_empty());
}

#[test]
fn scan_finds_the_server() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);

    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));

    assert!(client.is_channel_known());
    assert_eq!(state.server(), Some(SERVER));
    assert_eq!(exchange(&mut client, b"abc"), Some(b"cba".to_vec()));
    assert_eq!(server.stop(), [b"abc"]);
}

#[test]
fn scan_without_server_keeps_the_known_channel() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    server.stop();

    assert_eq!(wake_up(&air, &state).scan(5), Ok(None));

    assert_eq!(state.channel(), Some(SERVER_CHANNEL));
}

#[test]
fn known_server_needs_a_single_round_trip() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let frames_before = air.log().len();

    let response = exchange(&mut wake_up(&air, &state), b"abc");

    assert_eq!(response, Some(b"cba".to_vec()));
    let log = air.log();
    assert_eq!(log.len() - frames_before, 2);
    let request = &log[frames_before].data;
    assert_eq!(request[4..10], SERVER);
}

#[test]
fn restarted_server_is_convinced_by_repeating_the_request() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    server.stop();
    let server = EchoServer::start(&air);

    let response = exchange(&mut wake_up(&air, &state), b"abc");

    assert_eq!(response, Some(b"cba".to_vec()));
    assert_eq!(server.stop(), [b"abc"]);
}

#[test]
fn client_starts_again_after_power_loss() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    connected_state(&air);

    connected_state(&air);

    assert_eq!(server.stop(), [b"first", b"first"]);
}

#[test]
fn moved_server_is_found_by_another_scan() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    air.move_station(SERVER, 11);
    let mut client = wake_up(&air, &state);
    assert_eq!(exchange(&mut client, b"abc"), None);

    assert_eq!(client.scan(DWELL_MS), Ok(Some(11)));

    assert_eq!(exchange(&mut client, b"abc"), Some(b"cba".to_vec()));
}

#[test]
fn lost_request_can_be_sent_again() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);
    air.lose_next_frames(1);
    assert_eq!(exchange(&mut client, b"abc"), None);

    assert_eq!(exchange(&mut client, b"abc"), Some(b"cba".to_vec()));
    assert_eq!(server.stop(), [b"first".as_slice(), b"abc"]);
}

#[test]
fn response_to_an_earlier_try_is_accepted_once() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);

    client.send(b"abc").unwrap();
    client.send(b"def").unwrap();

    assert_eq!(receive(&mut client, b"def"), Some(b"cba".to_vec()));
    assert_eq!(receive(&mut client, b"def"), Some(b"fed".to_vec()));
    assert_eq!(receive(&mut client, b"def"), None);
}

#[test]
fn replayed_requests_are_ignored() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    connected_state(&air);
    let recorded = air.log();

    inject_all(&air, &sent_by(&recorded, CLIENT));

    thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(server.stop(), [b"first"]);
    assert_eq!(air.log().len(), recorded.len());
}

#[test]
fn requests_replayed_to_a_restarted_server_are_not_delivered() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    connected_state(&air);
    server.stop();
    let recorded = sent_by(&air.log(), CLIENT);
    let server = EchoServer::start(&air);

    inject_all(&air, &recorded);
    inject_all(&air, &recorded);

    thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(server.stop(), Vec::<Vec<u8>>::new());
}

#[test]
fn requests_of_a_former_session_are_not_delivered() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    connected_state(&air);
    let recorded = sent_by(&air.log(), CLIENT);
    let state = connected_state(&air);

    inject_all(&air, &recorded);

    assert_eq!(
        exchange(&mut wake_up(&air, &state), b"abc"),
        Some(b"cba".to_vec())
    );
    assert_eq!(server.stop(), [b"first".as_slice(), b"first", b"abc"]);
}

#[test]
fn replayed_responses_are_ignored() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    server.stop();
    let recorded = sent_by(&air.log(), SERVER);

    for state in [state, ClientState::uninited()] {
        let mut client = wake_up(&air, &state);
        let _ = client.scan(1);
        let _ = client.send(b"abc");
        for channel in 1..=13 {
            for frame in &recorded {
                air.inject(channel, &frame.data);
            }
        }
        assert_eq!(receive(&mut client, b"abc"), None);
    }
}

#[test]
fn wrong_key_gets_no_answer() {
    let air = Air::default();
    let server = EchoServer::start_with_key(&air, Key::new([2; 32]));
    let state = ClientState::uninited();

    assert_eq!(wake_up(&air, &state).scan(DWELL_MS), Ok(None));

    assert!(server.stop().is_empty());
    assert!(sent_by(&air.log(), SERVER).is_empty());
}

#[test]
fn payload_is_limited_to_a_single_frame() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);
    let request: Vec<u8> = (0..MAX_PAYLOAD_LEN).map(|index| index as u8).collect();

    let mut response = exchange(&mut client, &request).unwrap();
    response.reverse();
    assert_eq!(response, request);
    assert_eq!(
        client.send(&[0; MAX_PAYLOAD_LEN + 1]),
        Err(Error::PayloadTooLong)
    );
}

#[test]
fn nonces_are_never_reused() {
    let air = Air::default();
    for _ in 0..3 {
        let server = EchoServer::start(&air);
        for _ in 0..3 {
            let state = connected_state(&air);
            for _ in 0..3 {
                exchange(&mut wake_up(&air, &state), b"abc").unwrap();
            }
        }
        server.stop();
    }

    let mut nonces = HashSet::new();
    for frame in air.log() {
        assert!(nonces.insert((frame.sender, frame.data[32..44].to_vec())));
    }
}
