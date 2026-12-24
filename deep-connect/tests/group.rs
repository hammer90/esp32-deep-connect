//! Several servers with the same clients

mod common;

use std::{
    collections::HashSet,
    thread::sleep,
    time::{Duration, Instant},
};

use common::*;
use deep_connect::{
    simulation::{Air, SoftwareAes, TestRandom},
    ClientState, Key, MacAddress, Peer, Server,
};

const SPEED: u32 = 20;
const CHANNEL: u8 = 6;
const GROUP_KEY: Key = Key::new([9; 32]);
/// Simulated time for one try of a client
const PATIENCE_MS: u32 = 1_500;
const SCAN_DWELL_MS: u32 = 200;

fn address(server: u8) -> MacAddress {
    [2, 0, 0, 0, 1, server]
}

fn server_on(air: &Air, server: u8, channel: u8) -> TestServer {
    Server::new(
        air.radio(address(server), channel),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![Peer::new(7, KEY)],
    )
    .with_group(GROUP_KEY)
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

/// A primary server which knows the other ones already
fn start_group(
    air: &Air,
    secondaries: impl IntoIterator<Item = u8>,
) -> (EchoServer, Vec<EchoServer>) {
    let primary = start(air, 1);
    wait_until("no primary server", || primary.is_primary());
    let secondaries = secondaries
        .into_iter()
        .map(|server| start(air, server))
        .collect();
    wait_simulated(5);
    (primary, secondaries)
}

fn exchange(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    client.send(request).unwrap();
    receive_within(client, request, PATIENCE_MS)
}

fn connect(air: &Air, state: &ClientState) {
    let mut client = wake_up(air, state);
    assert_eq!(client.scan(SCAN_DWELL_MS), Ok(Some(CHANNEL)));
    assert_eq!(exchange(&mut client, b"first"), Some(b"tsrif".to_vec()));
}

fn frames_to_client(air: &Air) -> usize {
    air.log()
        .iter()
        .filter(|frame| frame.data[4..10] == CLIENT)
        .count()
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
fn servers_with_another_key_are_ignored() {
    let air = Air::accelerated(SPEED);
    let (primary, _) = start_group(&air, []);
    let foreign = Server::new(
        air.radio(address(2), CHANNEL),
        SoftwareAes,
        TestRandom,
        NETWORK,
        vec![],
    )
    .with_group(Key::new([8; 32]));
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
