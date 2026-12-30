//! Several servers with the same clients

mod common;

use std::{
    collections::HashSet,
    sync::Barrier,
    thread::{self, sleep},
    time::{Duration, Instant},
};

use common::*;
use deep_connect::{
    simulation::{frame_queue, Air, SoftwareAes, TestRandom},
    ClientState, Error, GroupConfig, Key, MacAddress, Peer, Role, Server, MAX_ANNOUNCEMENT_LEN,
};

const SPEED: u32 = 20;
const CHANNEL: u8 = 6;
const GROUP_KEY: Key = Key::new([9; 32]);
/// Simulated time for one try of a client
const PATIENCE_MS: u32 = 1_500;
const SCAN_DWELL_MS: u32 = 200;
const CLIENTS: [u8; 4] = [7, 8, 9, 10];

fn address(server: u8) -> MacAddress {
    [2, 0, 0, 0, 1, server]
}

fn server_on(air: &Air, server: u8, channel: u8) -> TestServer {
    server_with(air, server, channel, FRAME_BUFFERS)
}

fn server_with(air: &Air, server: u8, channel: u8, frame_buffers: usize) -> TestServer {
    Server::new(
        air.radio(address(server), channel),
        SoftwareAes,
        TestRandom,
        NETWORK,
        CLIENTS.map(|client| Peer::new(client, KEY)).into(),
        request_buffers(CLIENTS.len()),
        frame_queue(frame_buffers),
    )
    .unwrap()
    .with_group(GROUP_KEY, GroupConfig::default())
    .unwrap()
}

fn start(air: &Air, server: u8) -> EchoServer {
    EchoServer::spawn(server_on(air, server, CHANNEL))
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(10), "{}", what);
        sleep(Duration::from_millis(2));
    }
}

fn wait_simulated(seconds: u64) {
    sleep(Duration::from_secs(seconds) / SPEED);
}

fn simulated_ms(duration: u64) -> Duration {
    Duration::from_millis(duration) / SPEED
}

/// A primary server which knows the other ones already
fn start_group(
    air: &Air,
    secondaries: impl IntoIterator<Item = u8>,
) -> (EchoServer, Vec<EchoServer>) {
    start_slow_group(air, secondaries, Duration::ZERO, Duration::ZERO)
}

fn start_slow_group(
    air: &Air,
    secondaries: impl IntoIterator<Item = u8>,
    primary_time: Duration,
    secondary_time: Duration,
) -> (EchoServer, Vec<EchoServer>) {
    let primary = EchoServer::spawn_slow(server_on(air, 1, CHANNEL), primary_time);
    wait_until("no primary server", || primary.is_primary());
    let secondaries = secondaries
        .into_iter()
        .map(|server| EchoServer::spawn_slow(server_on(air, server, CHANNEL), secondary_time))
        .collect();
    wait_simulated(5);
    (primary, secondaries)
}

fn exchange(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    exchange_within(client, &[request], PATIENCE_MS)
}

fn connect(air: &Air, state: &ClientState) {
    connect_client(&mut wake_up(air, state));
}

fn connect_client(client: &mut TestClient) {
    assert_eq!(client.scan(SCAN_DWELL_MS), Ok(Some(CHANNEL)));
    assert_eq!(exchange(client, b"first"), Some(b"tsrif".to_vec()));
}

/// One for each of the [`CLIENTS`]
fn connected_states(air: &Air) -> [ClientState; CLIENTS.len()] {
    let states = CLIENTS.map(|client| {
        let state = ClientState::uninited();
        connect_client(&mut wake_up_group_client(client, air, &state));
        state
    });
    wait_simulated(2);
    states
}

fn wake_up_group_client<'s>(client: u8, air: &Air, state: &'s ClientState) -> TestClient<'s> {
    wake_up_as(client, address_of_client(client), air, state)
}

fn address_of_client(client: u8) -> MacAddress {
    [2, 0, 0, 0, 2, client]
}

/// Returns the requests, all of them are sent at about the same time
fn exchange_together(air: &Air, states: &[ClientState; CLIENTS.len()]) -> Vec<Vec<u8>> {
    let requests: Vec<_> = CLIENTS.map(|client| vec![client, 0]).into();
    let start = Barrier::new(CLIENTS.len());
    thread::scope(|scope| {
        for ((client, state), request) in CLIENTS.into_iter().zip(states).zip(&requests) {
            let start = &start;
            scope.spawn(move || {
                let mut client = wake_up_group_client(client, air, state);
                start.wait();
                let response = exchange(&mut client, request);
                assert_eq!(response, Some(vec![request[1], request[0]]));
            });
        }
    });
    requests
}

/// The order of requests sent together is random
fn ends_with_all(received: &[Vec<u8>], requests: &[Vec<u8>]) -> bool {
    let first = received.len().saturating_sub(requests.len());
    let mut last = received[first..].to_vec();
    last.sort();
    last == requests
}

fn frames_to_client(air: &Air) -> usize {
    frames_to(air, CLIENT)
}

fn frames_to(air: &Air, client: MacAddress) -> usize {
    air.log()
        .iter()
        .filter(|frame| frame.data[4..10] == client)
        .count()
}

fn frames_to_each_client(air: &Air) -> [usize; CLIENTS.len()] {
    CLIENTS.map(|client| frames_to(air, address_of_client(client)))
}

#[test]
fn single_server_becomes_primary() {
    let air = Air::accelerated(SPEED);
    let server = start(&air, 1);
    assert!(!server.is_primary());
    wait_until("no primary server", || server.is_primary());

    connect(&air, &ClientState::uninited());

    assert_eq!(server.stop(), [b"first"]);
}

#[test]
fn servers_starting_together_agree_on_a_primary() {
    let air = Air::accelerated(SPEED);
    let servers: Vec<_> = (1..=5).map(|server| start(&air, server)).collect();

    wait_until("no primary server", || {
        servers.iter().any(EchoServer::is_primary)
    });
    wait_simulated(20);

    let primaries = servers.iter().filter(|server| server.is_primary()).count();
    assert_eq!(primaries, 1);
}

#[test]
fn all_servers_receive_but_only_one_answers() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, 2..=5);
    let state = ClientState::uninited();
    connect(&air, &state);
    let frames_before = frames_to_client(&air);

    for request in [b"abc", b"def"] {
        exchange(&mut wake_up(&air, &state), request).unwrap();
    }

    wait_simulated(2);
    assert_eq!(frames_to_client(&air) - frames_before, 2);
    let expected = [b"first".as_slice(), b"abc", b"def"];
    assert_eq!(primary.stop(), expected);
    for secondary in secondaries {
        assert!(!secondary.is_primary());
        assert_eq!(secondary.stop(), expected);
    }
}

#[test]
fn all_servers_join_the_parts_but_only_one_answers() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, 2..=3);
    let state = ClientState::uninited();
    connect(&air, &state);
    let frames_before = frames_to_client(&air);
    let mut client = wake_up(&air, &state);
    let parts: [&[u8]; 3] = [b"ab", b"cd", b"ef"];

    let response = exchange_within(&mut client, &parts, PATIENCE_MS);

    assert_eq!(response, Some(b"fedcba".to_vec()));
    wait_simulated(2);
    assert_eq!(frames_to_client(&air) - frames_before, 1);
    let expected = [b"first".as_slice(), b"abcdef"];
    assert_eq!(primary.stop(), expected);
    for secondary in secondaries {
        assert_eq!(secondary.stop(), expected);
    }
}

#[test]
fn late_server_joins_without_disturbing_the_client() {
    let air = Air::accelerated(SPEED);
    let (primary, _) = start_group(&air, []);
    let state = ClientState::uninited();
    connect(&air, &state);
    // would take over if the established one had to defend itself by its address
    let late = start(&air, 0);
    wait_simulated(5);
    let frames_before = frames_to_client(&air);

    let response = exchange(&mut wake_up(&air, &state), b"abc");

    assert_eq!(response, Some(b"cba".to_vec()));
    wait_simulated(20);
    assert_eq!(frames_to_client(&air) - frames_before, 1);
    assert!(primary.is_primary());
    assert!(!late.is_primary());
    assert_eq!(late.stop(), [b"abc"]);
}

#[test]
fn secondary_answers_instead_of_a_silent_primary() {
    let air = Air::accelerated(SPEED);
    let mute = EchoServer::spawn_mute(server_on(&air, 1, CHANNEL));
    wait_until("no primary server", || mute.is_primary());
    let secondaries = [2, 3].map(|server| start(&air, server));
    wait_simulated(5);
    let state = ClientState::uninited();

    connect(&air, &state);

    wait_simulated(1);
    assert_eq!(state.server(), Some(address(2)));
    assert!(mute.is_primary());
    for server in secondaries.into_iter().chain([mute]) {
        assert_eq!(server.stop(), [b"first"]);
    }
}

#[test]
fn crash_is_not_noticed_by_a_connected_client() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2, 3]);
    let state = ClientState::uninited();
    connect(&air, &state);
    primary.stop();
    let frames_before = frames_to_client(&air);

    let response = exchange(&mut wake_up(&air, &state), b"abc");

    assert_eq!(response, Some(b"cba".to_vec()));
    wait_simulated(1);
    assert_eq!(frames_to_client(&air) - frames_before, 1);
    for secondary in secondaries {
        assert_eq!(secondary.stop(), [b"first".as_slice(), b"abc"]);
    }
}

#[test]
fn crash_is_not_noticed_by_clients_sending_together() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2, 3]);
    let states = connected_states(&air);
    primary.stop();
    let frames_before = frames_to_each_client(&air);

    let requests = exchange_together(&air, &states);

    wait_simulated(1);
    assert_eq!(
        frames_to_each_client(&air),
        frames_before.map(|count| count + 1)
    );
    for secondary in secondaries {
        assert!(ends_with_all(&secondary.stop(), &requests));
    }
}

/// The last client waits longer than a secondary server would do for a single request
#[test]
fn slow_primary_answers_clients_sending_together_alone() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_slow_group(&air, [2, 3], simulated_ms(150), Duration::ZERO);
    let states = connected_states(&air);
    let frames_before = frames_to_each_client(&air);

    let requests = exchange_together(&air, &states);

    wait_simulated(1);
    assert_eq!(
        frames_to_each_client(&air),
        frames_before.map(|count| count + 1)
    );
    for server in secondaries.into_iter().chain([primary]) {
        assert!(ends_with_all(&server.stop(), &requests));
    }
}

#[test]
fn repetitions_by_the_hardware_do_not_displace_other_clients() {
    let air = Air::accelerated(SPEED);
    air.repeat_each_frame(31);
    let server = EchoServer::spawn_slow(
        server_with(&air, 1, CHANNEL, CLIENTS.len()),
        simulated_ms(200),
    );
    wait_until("no primary server", || server.is_primary());
    let states = connected_states(&air);

    let requests = exchange_together(&air, &states);

    assert!(ends_with_all(&server.stop(), &requests));
}

#[test]
fn slow_secondary_notices_the_responses_of_the_primary() {
    let air = Air::accelerated(SPEED);
    let (_primary, secondaries) = start_slow_group(&air, [2], Duration::ZERO, simulated_ms(400));
    let states = connected_states(&air);
    let frames_before = frames_to_each_client(&air);

    let requests = exchange_together(&air, &states);

    wait_until("requests are lost", || {
        ends_with_all(&secondaries[0].requests(), &requests)
    });
    wait_simulated(1);
    assert_eq!(
        frames_to_each_client(&air),
        frames_before.map(|count| count + 1)
    );
}

#[test]
fn secondary_loses_no_request_of_a_burst() {
    const BURST: u8 = 20;

    let air = Air::accelerated(SPEED);
    let mute = EchoServer::spawn_mute(server_on(&air, 1, CHANNEL));
    wait_until("no primary server", || mute.is_primary());
    let secondary = start(&air, 2);
    wait_simulated(5);
    let state = ClientState::uninited();
    connect(&air, &state);
    let mut client = wake_up(&air, &state);

    for request in 0..BURST {
        exchange_within(&mut client, &[&[request]], 0);
    }

    wait_until("requests are lost", || {
        secondary.requests().len() > usize::from(BURST)
    });
    let burst: Vec<_> = (0..BURST).map(|request| vec![request]).collect();
    assert_eq!(secondary.stop()[1..], burst);
}

#[test]
fn secondary_becomes_primary_after_a_crash() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2, 3]);
    let state = ClientState::uninited();
    connect(&air, &state);
    primary.stop();

    wait_until("no new primary server", || secondaries[0].is_primary());

    assert!(!secondaries[1].is_primary());
    let frames_before = frames_to_client(&air);
    assert_eq!(
        exchange(&mut wake_up(&air, &state), b"abc"),
        Some(b"cba".to_vec())
    );
    assert_eq!(frames_to_client(&air) - frames_before, 1);
    connect(&air, &ClientState::uninited());
}

#[test]
fn restarted_primary_continues_as_secondary() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2]);
    let state = ClientState::uninited();
    connect(&air, &state);
    primary.stop();
    wait_until("no new primary server", || secondaries[0].is_primary());

    let restarted = start(&air, 1);
    wait_simulated(20);

    assert!(!restarted.is_primary());
    assert!(secondaries[0].is_primary());
    exchange(&mut wake_up(&air, &state), b"abc").unwrap();
    wait_simulated(1);
    assert_eq!(restarted.stop(), [b"abc"]);
}

#[test]
fn newer_one_of_two_primaries_gives_way() {
    let air = Air::accelerated(SPEED);
    let established = start(&air, 2);
    wait_until("no primary server", || established.is_primary());
    wait_simulated(5);
    let newer = EchoServer::spawn(server_on(&air, 1, 11));
    wait_until("no separated primary server", || newer.is_primary());

    air.move_station(address(1), CHANNEL);

    wait_until("still two primary servers", || !newer.is_primary());
    wait_simulated(20);
    assert!(established.is_primary());
    assert!(!newer.is_primary());
}

#[test]
fn recorded_frames_do_not_convince_a_restarted_server() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2]);
    connect(&air, &ClientState::uninited());
    primary.stop();
    for secondary in secondaries {
        secondary.stop();
    }
    let recorded = air.log();
    let restarted = start(&air, 3);

    wait_until("replayed beacons prevent the election", || {
        for frame in &recorded {
            air.inject(CHANNEL, &frame.data);
        }
        restarted.is_primary()
    });

    assert!(restarted.stop().is_empty());
}

#[test]
fn recorded_request_is_refused_after_separated_servers_met() {
    const OTHER_CHANNEL: u8 = 11;

    let air = Air::accelerated(SPEED);
    let experienced = start(&air, 1);
    let other = EchoServer::spawn(server_on(&air, 2, OTHER_CHANNEL));
    wait_until("no separated primary servers", || {
        experienced.is_primary() && other.is_primary()
    });
    connect(&air, &ClientState::uninited());
    let state = ClientState::uninited();
    connect(&air, &state);
    air.move_station(address(1), 13);
    let mut client = wake_up(&air, &state);
    assert_eq!(client.scan(SCAN_DWELL_MS), Ok(Some(OTHER_CHANNEL)));
    assert_eq!(exchange(&mut client, b"last"), Some(b"tsal".to_vec()));
    let recorded = sent_by(&air.log(), CLIENT).pop().unwrap();
    let requests = [&experienced, &other].map(EchoServer::requests);

    air.move_station(address(1), OTHER_CHANNEL);
    wait_until("both servers are still primary", || {
        experienced.is_primary() != other.is_primary()
    });
    wait_simulated(5);
    air.inject(OTHER_CHANNEL, &recorded.data);
    wait_simulated(2);

    assert_eq!([&experienced, &other].map(EchoServer::requests), requests);
    assert_eq!(exchange(&mut client, b"next"), Some(b"txen".to_vec()));
}

fn receive_until(server: &mut TestServer, mut condition: impl FnMut(&TestServer) -> bool) {
    let start = Instant::now();
    while !condition(server) {
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(server.receive(&mut [0; 8], 100).unwrap().is_none());
    }
}

fn announcement_of_primary(server: &TestServer) -> Option<Vec<u8>> {
    server
        .other_servers()
        .find(|other| other.role == Role::Primary)
        .map(|primary| primary.announcement.to_vec())
}

#[test]
fn announcement_reaches_the_other_servers() {
    let air = Air::accelerated(SPEED);
    let longest = [42; MAX_ANNOUNCEMENT_LEN];
    let mut announcing = server_on(&air, 1, CHANNEL);
    announcing.announce(&longest).unwrap();
    assert_eq!(announcing.announce(&[1; 33]), Err(Error::PayloadTooLong));
    let primary = EchoServer::spawn(announcing);
    wait_until("no primary server", || primary.is_primary());
    let mut secondary = server_on(&air, 2, CHANNEL);
    assert_eq!(secondary.other_servers().count(), 0);

    receive_until(&mut secondary, |server| {
        announcement_of_primary(server).as_deref() == Some(&longest)
    });

    let others: Vec<_> = secondary.other_servers().collect();
    assert_eq!(others.len(), 1);
    assert_eq!(others[0].address, address(1));

    primary.stop();
    receive_until(&mut secondary, |server| server.other_servers().count() == 0);
}

#[test]
fn announcement_can_be_replaced_and_does_not_affect_the_clients() {
    let air = Air::accelerated(SPEED);
    let primary = start(&air, 1);
    wait_until("no primary server", || primary.is_primary());
    let mut announcing = server_on(&air, 2, CHANNEL);
    let mut observer = server_on(&air, 3, CHANNEL);
    let state = ClientState::uninited();
    connect(&air, &state);

    for announcement in [b"first".as_slice(), b"", b"another one"] {
        announcing.announce(announcement).unwrap();
        receive_until(&mut observer, |observer| {
            announcing.receive(&mut [0; 8], 100).unwrap();
            let mut others = observer.other_servers();
            others.any(|other| other.address == address(2) && other.announcement == announcement)
        });
    }

    primary.stop();
    drop(observer);
    let successor = EchoServer::spawn(announcing);
    assert_eq!(
        exchange(&mut wake_up(&air, &state), b"abc"),
        Some(b"cba".to_vec())
    );
    assert_eq!(successor.stop(), [b"abc"]);
}

#[test]
fn invalid_config_is_refused() {
    let config = GroupConfig {
        primary_timeout_ms: 1_000,
        ..Default::default()
    };

    let result = server_on(&Air::default(), 1, CHANNEL).with_group(GROUP_KEY, config);

    assert_eq!(result.err(), Some(Error::InvalidConfig));
}

#[test]
fn client_with_the_id_of_the_servers_is_refused() {
    let server = Server::new(
        Air::default().radio(address(1), CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![Peer::new(7, KEY), Peer::new(0, KEY)],
        request_buffers(1),
        frame_queue(FRAME_BUFFERS),
    )
    .unwrap();

    let result = server.with_group(GROUP_KEY, GroupConfig::default());

    assert_eq!(result.err(), Some(Error::ReservedClientId));
}

#[test]
fn servers_with_another_key_are_ignored() {
    let air = Air::accelerated(SPEED);
    let (primary, _) = start_group(&air, []);
    let foreign = Server::new(
        air.radio(address(2), CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![],
        request_buffers(1),
        frame_queue(FRAME_BUFFERS),
    )
    .unwrap()
    .with_group(Key::new([8; 32]), GroupConfig::default())
    .unwrap();
    let foreign = EchoServer::spawn(foreign);

    wait_until("foreign server is part of the group", || {
        foreign.is_primary()
    });

    assert!(primary.is_primary());
}

#[test]
fn nonces_are_never_reused() {
    let air = Air::accelerated(SPEED);
    let (primary, secondaries) = start_group(&air, [2, 3]);
    let state = ClientState::uninited();
    connect(&air, &state);
    primary.stop();
    exchange(&mut wake_up(&air, &state), b"abc").unwrap();
    wait_until("no new primary server", || secondaries[0].is_primary());
    exchange(&mut wake_up(&air, &state), b"def").unwrap();

    let mut nonces = HashSet::new();
    for frame in air.log() {
        assert!(nonces.insert(frame.data[32..44].to_vec()));
    }
}
