mod common;

use std::{
    collections::HashSet,
    num::NonZeroU8,
    slice,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use common::*;
use deep_connect::{
    simulation::{frame_queue, Air, AirFrame, SoftwareAes, TestRandom},
    Block, BlockCipher, Client, ClientState, Credentials, Error, Key, MacAddress, Peer, Server,
    MAX_PAYLOAD_LEN,
};

const SERVER: MacAddress = [2, 0, 0, 0, 0, 2];
const SERVER_CHANNEL: u8 = 6;
const OTHER_CLIENT_ID: NonZeroU8 = NonZeroU8::new(6).unwrap();

impl EchoServer {
    fn start(air: &Air) -> Self {
        Self::start_with_key(air, KEY)
    }

    fn start_with_key(air: &Air, key: Key) -> Self {
        Self::spawn(server(air, key))
    }
}

fn server(air: &Air, key: Key) -> TestServer {
    Server::new(
        air.radio(SERVER, SERVER_CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![
            Peer::new(OTHER_CLIENT_ID, Key::new([6; 32])),
            Peer::new(CLIENT_ID, key),
        ],
        request_buffers(3),
        frame_queue(FRAME_BUFFERS),
    )
    .unwrap()
}

fn exchange(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    exchange_parts(client, &[request])
}

fn exchange_parts(client: &mut TestClient, parts: &[&[u8]]) -> Option<Vec<u8>> {
    exchange_within(client, parts, TIMEOUT_MS)
}

fn connected_state(air: &Air) -> ClientState {
    let state = ClientState::uninited();
    let mut client = wake_up(air, &state);
    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));
    assert_eq!(exchange(&mut client, b"first"), Some(b"tsrif".to_vec()));
    state
}

fn connected_state_of_stopped_server(air: &Air) -> ClientState {
    let server = EchoServer::start(air);
    let state = connected_state(air);
    server.stop();
    state
}

fn inject_all(air: &Air, frames: &[AirFrame]) {
    inject_all_on(air, SERVER_CHANNEL, frames);
}

fn inject_all_on(air: &Air, channel: u8, frames: &[AirFrame]) {
    for frame in frames {
        air.inject(channel, &frame.data);
    }
}

/// Slower than the frames of an attacker arrive
struct SlowAes;

impl BlockCipher for SlowAes {
    fn encrypt_block(&mut self, key: &Key, block: &mut Block) {
        thread::sleep(Duration::from_micros(200));
        SoftwareAes.encrypt_block(key, block);
    }
}

/// Returns the duration of an exchange without an answer of the server
fn exchange_during_flood(air: &Air, state: &ClientState, frame: &AirFrame) -> Duration {
    const MAX_FLOOD: Duration = Duration::from_secs(3);

    let credentials = Credentials {
        network: NETWORK,
        client: CLIENT_ID,
        key: KEY,
    };
    let mut client = Client::new(
        air.radio(CLIENT, SERVER_CHANNEL),
        SlowAes,
        TestRandom,
        credentials,
        state,
        frame_queue(4),
    )
    .unwrap();
    let is_finished = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !is_finished.load(Ordering::Relaxed) && start.elapsed() < MAX_FLOOD {
                inject_all(air, slice::from_ref(frame));
                thread::sleep(Duration::from_micros(50));
            }
        });
        let start = Instant::now();
        let response = client.exchange(b"request", &mut [0; 8], TIMEOUT_MS, true);
        let duration = start.elapsed();
        is_finished.store(true, Ordering::Relaxed);
        assert_eq!(response, Ok(None));
        duration
    })
}

#[test]
fn flood_of_useless_frames_does_not_extend_the_timeout() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    server.stop();
    let recorded = sent_by(&air.log(), SERVER).pop().unwrap();
    let mut forged = recorded.clone();
    *forged.data.last_mut().unwrap() ^= 1;

    for frame in [recorded, forged] {
        let duration = exchange_during_flood(&air, &state, &frame);

        let timeout = Duration::from_millis(TIMEOUT_MS.into());
        assert!(duration > timeout / 2, "{:?}", duration);
        assert!(duration < 2 * timeout, "{:?}", duration);
    }
}

#[test]
fn server_without_request_buffer_is_refused() {
    let server = Server::new(
        Air::default().radio(SERVER, SERVER_CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![],
        request_buffers(0),
        frame_queue(FRAME_BUFFERS),
    );

    assert_eq!(server.err(), Some(Error::NoRequestBuffer));
}

#[test]
fn clients_with_the_same_id_are_refused() {
    let server = Server::new(
        Air::default().radio(SERVER, SERVER_CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        [CLIENT_ID, OTHER_CLIENT_ID, CLIENT_ID].map(|client| Peer::new(client, KEY)),
        request_buffers(1),
        frame_queue(FRAME_BUFFERS),
    );

    assert_eq!(server.err(), Some(Error::DuplicateClientId(CLIENT_ID)));
}

#[test]
fn response_to_the_client_of_another_server_is_an_error() {
    let air = Air::default();
    let state = connected_state_of_stopped_server(&air);
    let mut server = server(&air, KEY);
    let mut other_server = Server::new(
        air.radio(SERVER, SERVER_CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK.derived(1),
        [Peer::new(OTHER_CLIENT_ID, KEY)],
        request_buffers(1),
        frame_queue(FRAME_BUFFERS),
    )
    .unwrap();

    let request = thread::scope(|scope| {
        let request = scope.spawn(|| server.receive(&mut [0; 3], 10_000).unwrap().unwrap());
        assert_eq!(exchange(&mut wake_up(&air, &state), b"abc"), None);
        request.join().unwrap()
    });

    let result = other_server.respond(request.reply_to.unwrap(), b"cba");
    assert_eq!(result, Err(Error::UnknownClient));
}

#[test]
fn frame_queue_is_used_by_a_single_client_or_server() {
    let air = Air::default();
    let frames = frame_queue(FRAME_BUFFERS);
    let state = ClientState::uninited();
    let new_client = || {
        let credentials = Credentials {
            network: NETWORK,
            client: CLIENT_ID,
            key: KEY,
        };
        let radio = air.radio(CLIENT, 1);
        Client::new(radio, SoftwareAes, TestRandom, credentials, &state, frames)
    };
    let new_server = || {
        let radio = air.radio(SERVER, SERVER_CHANNEL);
        let buffers = request_buffers(1);
        Server::new(
            radio,
            SoftwareAes,
            TestRandom,
            NETWORK,
            vec![],
            buffers,
            frames,
        )
    };

    let client = new_client().unwrap();
    assert_eq!(new_client().err(), Some(Error::FrameQueueInUse));
    assert_eq!(new_server().err(), Some(Error::FrameQueueInUse));
    drop(client);

    let _server = new_server().unwrap();
    assert_eq!(new_client().err(), Some(Error::FrameQueueInUse));
}

/// All clients of a device share its radio
#[test]
fn channel_changed_by_another_client_is_restored() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);
    assert_eq!(exchange(&mut client, b"abc"), Some(b"cba".to_vec()));

    air.move_station(CLIENT, 13);

    assert_eq!(exchange(&mut client, b"def"), Some(b"fed".to_vec()));
}

#[test]
fn channel_is_unknown_without_scan() {
    let air = Air::default();
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);

    assert!(!client.is_channel_known());
    assert_eq!(
        client.exchange(b"request", &mut [], TIMEOUT_MS, true),
        Err(Error::UnknownChannel)
    );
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
fn late_response_to_an_earlier_try_is_accepted_once() {
    let air = Air::default();
    let _server = EchoServer::spawn_slow(server(&air, KEY), Duration::from_millis(100));
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);

    assert_eq!(exchange_within(&mut client, &[b"abc"], 20), None);

    assert_eq!(exchange(&mut client, b"def"), Some(b"cba".to_vec()));
    assert_eq!(exchange(&mut client, b"ghi"), Some(b"fed".to_vec()));
}

#[test]
fn discarded_responses_are_not_accepted_by_later_calls() {
    const TOO_SHORT_MS: u32 = 20;
    const PATIENCE_MS: u32 = 2_000;

    let air = Air::default();
    let _server = EchoServer::spawn_slow(server(&air, KEY), Duration::from_millis(100));
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);
    let mut exchange = |request: &[u8; 3], timeout_ms, discard_earlier_responses| {
        let mut buffer = [0; 3];
        client
            .exchange(request, &mut buffer, timeout_ms, discard_earlier_responses)
            .unwrap()
            .map(|_| buffer)
    };

    assert_eq!(exchange(b"abc", TOO_SHORT_MS, false), None);
    assert_eq!(exchange(b"def", PATIENCE_MS, true), Some(*b"fed"));

    assert_eq!(exchange(b"ghi", TOO_SHORT_MS, false), None);
    assert_eq!(exchange(b"jkl", TOO_SHORT_MS, true), None);
    assert_eq!(exchange(b"mno", PATIENCE_MS, false), Some(*b"lkj"));
    assert_eq!(exchange(b"pqr", PATIENCE_MS, false), Some(*b"onm"));
}

#[test]
fn late_response_is_accepted_after_a_scan() {
    let air = Air::default();
    let mut server = server(&air, KEY);
    let server = thread::spawn(move || {
        let requests = [(); 2].map(|()| {
            let request = server.receive(&mut [0; 3], 10_000).unwrap().unwrap();
            request.reply_to.unwrap()
        });
        for (response, reply_to) in [b"1", b"2"].into_iter().zip(requests) {
            server.respond(reply_to, response).unwrap();
        }
    });
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);
    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));
    assert_eq!(exchange(&mut client, b"abc"), None);

    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));

    assert_eq!(exchange(&mut client, b"def"), Some(b"1".to_vec()));
    assert_eq!(exchange(&mut client, b"ghi"), Some(b"2".to_vec()));
    server.join().unwrap();
}

/// Otherwise somebody else could make the client send its request again and again
#[test]
fn replayed_welcome_does_not_repeat_the_request() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);
    assert_eq!(client.scan(DWELL_MS), Ok(Some(SERVER_CHANNEL)));
    server.stop();
    let welcome = sent_by(&air.log(), SERVER);
    let frames_before = air.log().len();

    inject_all(&air, &welcome);
    inject_all(&air, &welcome);

    assert_eq!(exchange(&mut client, b"abc"), None);
    assert_eq!(air.log().len(), frames_before + 1);
}

#[test]
fn replayed_requests_are_ignored() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    connected_state(&air);
    let recorded = air.log();

    inject_all(&air, &sent_by(&recorded, CLIENT));

    thread::sleep(Duration::from_millis(50));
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

    thread::sleep(Duration::from_millis(50));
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

    let replay_on_all_channels = || {
        for channel in 1..=13 {
            inject_all_on(&air, channel, &recorded);
        }
    };

    let mut client = wake_up(&air, &state);
    replay_on_all_channels();
    assert_eq!(client.scan(1), Ok(None));
    replay_on_all_channels();
    assert_eq!(exchange(&mut client, b"abc"), None);

    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);
    replay_on_all_channels();
    assert_eq!(client.scan(1), Ok(None));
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
        client.exchange(&[0; MAX_PAYLOAD_LEN + 1], &mut [], TIMEOUT_MS, true),
        Err(Error::PayloadTooLong)
    );
}

#[test]
fn parts_are_received_as_a_single_request() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    let frames_before = air.log().len();
    let request: Vec<u8> = (0..2 * MAX_PAYLOAD_LEN + 5)
        .map(|index| (index % 251) as u8)
        .collect();
    let parts: Vec<_> = request.chunks(MAX_PAYLOAD_LEN).collect();

    let response = exchange_parts(&mut wake_up(&air, &state), &parts).unwrap();

    let expected: Vec<_> = request
        .iter()
        .rev()
        .take(MAX_PAYLOAD_LEN)
        .copied()
        .collect();
    assert_eq!(response, expected);
    assert_eq!(air.log().len() - frames_before, 4);
    assert_eq!(server.stop(), [b"first".to_vec(), request]);
}

#[test]
fn restarted_server_is_convinced_by_repeating_all_parts_once() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    server.stop();
    let server = EchoServer::start(&air);
    let frames_before = air.log().len();
    let mut client = wake_up(&air, &state);

    let response = exchange_parts(&mut client, &[b"ab", b"cd"]);

    assert_eq!(response, Some(b"dcba".to_vec()));
    let frames = &air.log()[frames_before..];
    assert_eq!(sent_by(frames, CLIENT).len(), 4);
    assert_eq!(sent_by(frames, SERVER).len(), 2);
    assert_eq!(client.next_response(&mut [0; 4], TIMEOUT_MS), Ok(None));
    assert_eq!(server.stop(), [b"abcd"]);
}

#[test]
fn incomplete_request_is_not_delivered_but_can_be_sent_again() {
    let air = Air::default();
    let server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);
    let parts: [&[u8]; 2] = [b"ab", b"cd"];
    air.lose_next_frames(1);
    assert_eq!(exchange_parts(&mut client, &parts), None);

    assert_eq!(exchange_parts(&mut client, &parts), Some(b"dcba".to_vec()));
    assert_eq!(server.stop(), [b"first".as_slice(), b"abcd"]);
}

#[test]
fn request_without_parts_is_refused() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let frames_before = air.log().len();

    let result = wake_up(&air, &state).exchange_parts(&[], &mut [], TIMEOUT_MS, true);

    assert_eq!(result, Err(Error::NoRequestPart));
    assert_eq!(air.log().len(), frames_before);
}

#[test]
fn response_exceeding_the_buffer_is_an_error() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let mut client = wake_up(&air, &state);

    let result = client.exchange(b"abc", &mut [0; 2], TIMEOUT_MS, true);

    assert_eq!(result, Err(Error::ResponseTooLong));
    assert_eq!(exchange(&mut client, b"def"), Some(b"fed".to_vec()));
}

#[test]
fn request_exceeding_the_buffer_of_the_server_is_an_error() {
    let air = Air::default();
    let state = connected_state_of_stopped_server(&air);
    let mut server = server(&air, KEY);

    let received = thread::scope(|scope| {
        let received = scope.spawn(|| {
            [(); 2].map(|()| {
                let received = server.receive(&mut [0; 4], 10_000);
                received.map(|request| request.unwrap().len)
            })
        });
        let mut client = wake_up(&air, &state);
        assert_eq!(exchange_parts(&mut client, &[b"abc", b"de"]), None);
        assert_eq!(exchange(&mut client, b"fghi"), None);
        received.join().unwrap()
    });

    let too_long = Error::RequestTooLong {
        client: CLIENT_ID,
        len: 5,
    };
    assert_eq!(received, [Err(too_long), Ok(4)]);
}

#[test]
fn nothing_is_sent_if_a_part_is_too_long() {
    let air = Air::default();
    let _server = EchoServer::start(&air);
    let state = connected_state(&air);
    let frames_before = air.log().len();

    let parts: [&[u8]; 2] = [b"ab", &[0; MAX_PAYLOAD_LEN + 1]];
    let result = wake_up(&air, &state).exchange_parts(&parts, &mut [], TIMEOUT_MS, true);

    assert_eq!(result, Err(Error::PayloadTooLong));
    assert_eq!(air.log().len(), frames_before);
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

const PARTS: [&[u8]; 3] = [b"a", b"bb", b"ccc"];

/// Answers a single request with all `PARTS`
fn respond_with_parts(air: &Air) -> thread::JoinHandle<()> {
    let mut server = server(air, KEY);
    thread::spawn(move || {
        let mut buffer = [0; MAX_PAYLOAD_LEN];
        let request = server.receive(&mut buffer, 5_000).unwrap().unwrap();
        let reply_to = request.reply_to.unwrap();
        let (last, others) = PARTS.split_last().unwrap();
        for part in others {
            server.respond_partially(&reply_to, part).unwrap();
        }
        server.respond(reply_to, last).unwrap();
    })
}

type Part = Option<(Vec<u8>, bool)>;

fn first_part(client: &mut TestClient, request: &[u8]) -> Part {
    let mut buffer = [0; MAX_PAYLOAD_LEN];
    let response = client
        .exchange(request, &mut buffer, TIMEOUT_MS, false)
        .unwrap()?;
    Some((buffer[..response.len].to_vec(), response.is_partial))
}

fn next_part(client: &mut TestClient) -> Part {
    let mut buffer = [0; MAX_PAYLOAD_LEN];
    let response = client.next_response(&mut buffer, TIMEOUT_MS).unwrap()?;
    Some((buffer[..response.len].to_vec(), response.is_partial))
}

#[test]
fn request_is_pending_until_the_last_response() {
    let air = Air::default();
    let server = respond_with_parts(&air);
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);
    client.scan(DWELL_MS).unwrap();

    let first = first_part(&mut client, b"abc");

    assert_eq!(first, Some((b"a".to_vec(), true)));
    assert_eq!(next_part(&mut client), Some((b"bb".to_vec(), true)));
    assert_eq!(next_part(&mut client), Some((b"ccc".to_vec(), false)));
    server.join().unwrap();

    inject_all(&air, &sent_by(&air.log(), SERVER));
    assert_eq!(next_part(&mut client), None);
}

#[test]
fn later_request_keeps_the_partially_answered_one_pending() {
    let air = Air::default();
    let server = respond_with_parts(&air);
    let state = ClientState::uninited();
    let mut client = wake_up(&air, &state);
    client.scan(DWELL_MS).unwrap();

    let first = first_part(&mut client, b"abc");
    assert_eq!(first, Some((b"a".to_vec(), true)));
    server.join().unwrap();

    let next = first_part(&mut client, b"def");

    assert_eq!(next, Some((b"bb".to_vec(), true)));
    assert_eq!(next_part(&mut client), Some((b"ccc".to_vec(), false)));
}
