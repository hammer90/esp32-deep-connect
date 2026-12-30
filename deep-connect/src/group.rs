//! Several servers sharing the same clients: beacons tell the others who is the primary one and
//! what is known about the sessions of the clients.

use core::cmp::Reverse;

use crate::{
    frame::{Context, Direction, Header},
    peer::PeerState,
    sequence::{random_token, Challenge, Sequence, NO_CHALLENGE, NO_SESSION},
    Key, MacAddress, Peer, Random,
};

/// Servers which can share the same clients
pub const MAX_SERVERS: usize = 8;

/// Longest announcement of a server, see [`Server::announce`](crate::Server::announce)
pub const MAX_ANNOUNCEMENT_LEN: usize = 32;

/// Client id of the frames exchanged between servers, can't be used by a client then
pub(crate) const SERVERS: u8 = 0;

const SECONDARY: u8 = 0;
const MAX_SENIORITY: u8 = 60;

const MAX_PEERS_PER_BEACON: usize = 16;
const PEER_LEN: usize = 1 + PeerState::LEN;
const TOKEN_LEN: usize = 8;
const ANSWERS: usize = 1 + TOKEN_LEN + 1;
pub(crate) const MAX_BEACON_LEN: usize = ANSWERS
    + (MAX_SERVERS - 1) * TOKEN_LEN
    + 1
    + MAX_ANNOUNCEMENT_LEN
    + MAX_PEERS_PER_BEACON * PEER_LEN;

/// Timing of a group, see [`Server::with_group`](crate::Server::with_group). All of its servers
/// should use the same values.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct GroupConfig {
    /// How often a server tells the other ones about itself and the clients
    pub beacon_interval_ms: u32,
    /// A server not heard for this time is gone, the primary one is replaced then. Has to outlast
    /// some lost beacons and a server which is busy with storing a message.
    pub primary_timeout_ms: u32,
    /// Added to `primary_timeout_ms` for each server with a lower address. Has to be longer than
    /// `beacon_interval_ms`, otherwise several servers become the primary one.
    pub election_stagger_ms: u32,
    /// Time of the primary server for its response before a secondary one answers instead. Keeps
    /// the radio of the client active, but the primary server might be busy with another message.
    pub takeover_delay_ms: u32,
    /// Added to `takeover_delay_ms` for each server with a lower address
    pub takeover_stagger_ms: u32,
}

impl GroupConfig {
    /// Otherwise the servers would replace each other all the time
    pub(crate) fn is_valid(&self) -> bool {
        self.beacon_interval_ms < self.primary_timeout_ms
    }
}

impl Default for GroupConfig {
    fn default() -> Self {
        Self {
            beacon_interval_ms: 1_000,
            primary_timeout_ms: 10_000,
            election_stagger_ms: 2_000,
            takeover_delay_ms: 300,
            takeover_stagger_ms: 100,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Role {
    /// Answers the clients
    Primary,
    /// Receives the requests as well, but only answers if the primary server does not
    Secondary,
}

/// Another server of the group which was heard recently
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct OtherServer<'a> {
    pub address: MacAddress,
    pub role: Role,
    /// Empty unless it called [`Server::announce`](crate::Server::announce)
    pub announcement: &'a [u8],
}

#[derive(Debug, Clone, Copy)]
struct Announcement {
    data: [u8; MAX_ANNOUNCEMENT_LEN],
    len: usize,
}

impl Announcement {
    const EMPTY: Self = Self {
        data: [0; MAX_ANNOUNCEMENT_LEN],
        len: 0,
    };

    fn new(announcement: &[u8]) -> Option<Self> {
        let mut data = [0; MAX_ANNOUNCEMENT_LEN];
        data.get_mut(..announcement.len())?
            .copy_from_slice(announcement);
        Some(Self {
            data,
            len: announcement.len(),
        })
    }

    fn as_bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

#[derive(Debug, Clone, Copy)]
struct Member {
    address: MacAddress,
    role: Role,
    announcement: Announcement,
    last: Sequence,
    /// Has to be answered to prove our own session
    challenge: Challenge,
    /// Our own challenge which proved the session of this member, it can't prove another one
    proven_by: Challenge,
    heard_at: u64,
}

const VACANT: Member = Member {
    address: [0; 6],
    role: Role::Secondary,
    announcement: Announcement::EMPTY,
    last: Sequence::uninited(),
    challenge: NO_CHALLENGE,
    proven_by: NO_CHALLENGE,
    heard_at: 0,
};

impl Member {
    fn is_vacant(&self) -> bool {
        self.address == VACANT.address
    }

    fn is_alive(&self, now: u64, config: &GroupConfig) -> bool {
        let gone_at = self.heard_at + u64::from(config.primary_timeout_ms);
        self.last.session != NO_SESSION && now < gone_at
    }
}

pub(crate) struct Group {
    key: Key,
    config: GroupConfig,
    own_address: MacAddress,
    challenge: Challenge,
    announcement: Announcement,
    members: [Member; MAX_SERVERS - 1],
    /// Number of beacons sent as primary server, but limited. A server which just became the
    /// primary one gives way to an established one.
    seniority: u8,
    primary_heard_at: u64,
    next_beacon_at: u64,
    next_peer: usize,
}

impl Group {
    pub fn new(
        key: Key,
        config: GroupConfig,
        own_address: MacAddress,
        random: &mut impl Random,
        now: u64,
    ) -> Self {
        Self {
            key,
            config,
            own_address,
            challenge: random_token(random),
            announcement: Announcement::EMPTY,
            members: [VACANT; MAX_SERVERS - 1],
            seniority: SECONDARY,
            primary_heard_at: now,
            next_beacon_at: now,
            next_peer: 0,
        }
    }

    pub fn context(&self) -> Context<'_> {
        Context {
            key: &self.key,
            direction: Direction::BetweenServers,
            client_session: NO_SESSION,
        }
    }

    pub fn role(&self) -> Role {
        role_of(self.seniority)
    }

    /// Returns whether it fits into a beacon, the previous one is kept if not
    pub fn announce(&mut self, announcement: &[u8]) -> bool {
        let announcement = Announcement::new(announcement);
        if let Some(announcement) = announcement {
            self.announcement = announcement;
        }
        announcement.is_some()
    }

    pub fn others(&self, now: u64) -> impl Iterator<Item = OtherServer<'_>> {
        self.members
            .iter()
            .filter(move |member| member.is_alive(now, &self.config))
            .map(|member| OtherServer {
                address: member.address,
                role: member.role,
                announcement: member.announcement.as_bytes(),
            })
    }

    pub fn contains(&self, address: MacAddress) -> bool {
        self.members.iter().any(|member| member.address == address)
    }

    pub fn has_company(&self, now: u64) -> bool {
        self.members
            .iter()
            .any(|member| member.is_alive(now, &self.config))
    }

    pub fn next_beacon_at(&self) -> u64 {
        self.next_beacon_at
    }

    /// When to answer a request received now if no other server does
    pub fn answer_at(&self, now: u64) -> u64 {
        match self.role() {
            Role::Primary => now,
            Role::Secondary => {
                now + u64::from(self.config.takeover_delay_ms)
                    + self.position(now) * u64::from(self.config.takeover_stagger_ms)
            }
        }
    }

    /// Returns whether a beacon has to be sent now
    pub fn advance(&mut self, now: u64) -> bool {
        let election_at = self.primary_heard_at
            + u64::from(self.config.primary_timeout_ms)
            + self.position(now) * u64::from(self.config.election_stagger_ms);
        let is_elected = self.role() == Role::Secondary && now >= election_at;
        if !is_elected && now < self.next_beacon_at {
            return false;
        }
        if is_elected || self.role() == Role::Primary {
            self.seniority = (self.seniority + 1).min(MAX_SENIORITY);
        }
        self.next_beacon_at = now + u64::from(self.config.beacon_interval_ms);
        true
    }

    /// Number of servers which take over before this one
    fn position(&self, now: u64) -> u64 {
        self.members
            .iter()
            .filter(|member| {
                member.is_alive(now, &self.config) && member.address < self.own_address
            })
            .count() as u64
    }

    /// Continues with the remaining peers in the next beacon if they do not fit into a single one
    pub fn write_beacon(&mut self, peers: &[Peer], beacon: &mut [u8; MAX_BEACON_LEN]) -> usize {
        let count = peers.len().min(MAX_PEERS_PER_BEACON);
        let start = self.next_peer;
        self.next_peer = (start + count) % peers.len().max(1);
        self.write(peers.iter().cycle().skip(start).take(count), beacon)
    }

    pub fn write<'p>(
        &self,
        peers: impl Iterator<Item = &'p Peer>,
        beacon: &mut [u8; MAX_BEACON_LEN],
    ) -> usize {
        let answers = self
            .members
            .iter()
            .filter(|member| member.challenge != NO_CHALLENGE);
        beacon[0] = self.seniority;
        beacon[1..ANSWERS - 1].copy_from_slice(&self.challenge);
        beacon[ANSWERS - 1] = answers.clone().count() as u8;
        let mut len = ANSWERS;
        for member in answers {
            beacon[len..len + TOKEN_LEN].copy_from_slice(&member.challenge);
            len += TOKEN_LEN;
        }
        let announcement = self.announcement.as_bytes();
        beacon[len] = announcement.len() as u8;
        len += 1;
        beacon[len..len + announcement.len()].copy_from_slice(announcement);
        len += announcement.len();
        for peer in peers {
            beacon[len] = peer.client.get();
            beacon[len + 1..len + PEER_LEN].copy_from_slice(&peer.state.to_bytes());
            len += PEER_LEN;
        }
        len
    }

    /// Returns what the sender knows about the clients, nothing if the beacon might be a replay
    pub fn accept<'b>(
        &mut self,
        header: &Header,
        beacon: &'b [u8],
        random: &mut impl Random,
        now: u64,
    ) -> impl Iterator<Item = (u8, PeerState)> + 'b {
        let peers = self.accept_sender(header, beacon, random, now);
        peers
            .unwrap_or_default()
            .as_chunks::<PEER_LEN>()
            .0
            .iter()
            .map(|[client, state @ ..]| (*client, PeerState::from_bytes(state)))
    }

    fn accept_sender<'b>(
        &mut self,
        header: &Header,
        beacon: &'b [u8],
        random: &mut impl Random,
        now: u64,
    ) -> Option<&'b [u8]> {
        let (&[seniority, ref challenge @ .., answer_count], remaining) =
            beacon.split_first_chunk::<ANSWERS>()?;
        let (answers, remaining) =
            remaining.split_at_checked(usize::from(answer_count) * TOKEN_LEN)?;
        let (&announcement_len, remaining) = remaining.split_first()?;
        let (announcement, peers) = remaining.split_at_checked(usize::from(announcement_len))?;
        let announcement = Announcement::new(announcement)?;

        let own_challenge = self.challenge;
        let index = self.index_of(header.sender, random);
        let member = &mut self.members[index];
        let is_known_session = header.sequence.session == member.last.session;
        if is_known_session && header.sequence.counter <= member.last.counter {
            return None;
        }
        member.challenge = *challenge;
        if !is_known_session {
            if member.proven_by == own_challenge {
                self.challenge = random_token(random);
                return None;
            }
            if !answers
                .chunks(TOKEN_LEN)
                .any(|answer| answer == own_challenge)
            {
                return None;
            }
            member.proven_by = own_challenge;
        }
        member.last = header.sequence;
        member.heard_at = now;
        member.role = role_of(seniority);
        member.announcement = announcement;

        if seniority != SECONDARY {
            self.hear_primary(seniority, header.sender, now);
        }
        Some(peers)
    }

    fn hear_primary(&mut self, seniority: u8, address: MacAddress, now: u64) {
        let is_outranked =
            (seniority, Reverse(address)) > (self.seniority, Reverse(self.own_address));
        if is_outranked {
            self.seniority = SECONDARY;
            self.primary_heard_at = now;
        }
    }

    fn index_of(&mut self, address: MacAddress, random: &mut impl Random) -> usize {
        if let Some(index) = self
            .members
            .iter()
            .position(|member| member.address == address)
        {
            return index;
        }
        let index = (0..self.members.len())
            .min_by_key(|&index| {
                let member = &self.members[index];
                (!member.is_vacant(), member.heard_at)
            })
            .unwrap_or_default();
        if !self.members[index].is_vacant() {
            // otherwise recorded beacons of the forgotten server would be accepted again
            self.challenge = random_token(random);
        }
        self.members[index] = Member { address, ..VACANT };
        index
    }
}

fn role_of(seniority: u8) -> Role {
    match seniority {
        SECONDARY => Role::Secondary,
        _ => Role::Primary,
    }
}

/// Written out, as the servers of a group are not updated at the same moment
#[cfg(test)]
mod beacon_format {
    use core::num::NonZeroU8;

    use super::*;
    use crate::{frame::BROADCAST, sequence::CountingRandom, NetworkId};

    const KEY: Key = Key::new([3; 32]);
    const OWN_ADDRESS: MacAddress = [2, 0, 0, 0, 0, 1];
    const OTHER_ADDRESS: MacAddress = [2, 0, 0, 0, 0, 2];

    #[rustfmt::skip]
    const CLIENT_STATE: [u8; 25] = [
        // client
        5,
        // generation, counter
        0, 0, 0, 1, 0, 0, 0, 2,
        // session
        9, 9, 9, 9, 9, 9, 9, 9,
        // challenge
        8, 8, 8, 8, 8, 8, 8, 8,
    ];

    fn group() -> Group {
        let random = &mut CountingRandom(1);
        Group::new(KEY, GroupConfig::default(), OWN_ADDRESS, random, 0)
    }

    fn written(group: &mut Group, peers: &[Peer]) -> Vec<u8> {
        let mut beacon = [0; MAX_BEACON_LEN];
        let len = group.write_beacon(peers, &mut beacon);
        beacon[..len].to_vec()
    }

    /// At 100 ms
    pub fn accept(group: &mut Group, beacon: &[u8]) -> Vec<(u8, PeerState)> {
        let header = Header {
            receiver: BROADCAST,
            sender: OTHER_ADDRESS,
            network: NetworkId::new([2, 1, 2, 3, 4]),
            client: SERVERS,
            sequence: Sequence {
                session: [6; 8],
                counter: 1,
            },
        };
        group
            .accept(&header, beacon, &mut CountingRandom(50), 100)
            .collect()
    }

    #[test]
    fn smallest_beacon() {
        // own challenge, no answers, no announcement
        let expected = |seniority| [seniority, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0];
        let mut group = group();
        assert_eq!(written(&mut group, &[]), expected(0));

        assert!(group.advance(10_000));

        assert_eq!(written(&mut group, &[]), expected(1));
    }

    #[test]
    fn beacon_with_everything() {
        #[rustfmt::skip]
        let received = [
            // seniority of a primary server, its challenge
            [3, 7, 7, 7, 7, 7, 7, 7, 7].as_slice(),
            // number of answers, answers to the challenges of other servers
            &[2, 4, 4, 4, 4, 4, 4, 4, 4, 1, 1, 1, 1, 1, 1, 1, 1],
            // length of the announcement, announcement
            &[3, 0xa1, 0xa2, 0xa3],
            &CLIENT_STATE,
        ]
        .concat();
        let mut group = group();

        let states = accept(&mut group, &received);

        let client_state = PeerState::from_bytes(CLIENT_STATE[1..].try_into().unwrap());
        assert_eq!(states, [(5, client_state)]);
        let others: Vec<_> = group.others(100).collect();
        assert_eq!(
            others,
            [OtherServer {
                address: OTHER_ADDRESS,
                role: Role::Primary,
                announcement: &[0xa1, 0xa2, 0xa3],
            }]
        );

        assert!(group.announce(&[0xb1, 0xb2]));
        let mut peer = Peer::new(NonZeroU8::new(5).unwrap(), KEY);
        peer.state = client_state;
        #[rustfmt::skip]
        let expected = [
            [0, 1, 1, 1, 1, 1, 1, 1, 1].as_slice(),
            &[1, 7, 7, 7, 7, 7, 7, 7, 7],
            &[2, 0xb1, 0xb2],
            &CLIENT_STATE,
        ]
        .concat();
        assert_eq!(written(&mut group, &[peer]), expected);
    }

    #[test]
    fn truncated_beacon_is_ignored() {
        let beacon = [
            0, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 0xa1, 0xa2,
        ];
        for len in 0..beacon.len() {
            let mut group = group();
            accept(&mut group, &beacon[..len]);
            assert_eq!(group.others(100).count(), 0);
        }
        let mut group = group();
        accept(&mut group, &beacon);
        assert_eq!(group.others(100).count(), 1);
    }
}

#[cfg(test)]
mod config {
    use super::{beacon_format::accept, *};
    use crate::sequence::CountingRandom;

    const CONFIG: GroupConfig = GroupConfig {
        beacon_interval_ms: 1_000,
        primary_timeout_ms: 5_000,
        election_stagger_ms: 70,
        takeover_delay_ms: 20,
        takeover_stagger_ms: 3,
    };

    fn group(config: GroupConfig) -> Group {
        let own_address = [2, 0, 0, 0, 0, 3];
        let random = &mut CountingRandom(1);
        Group::new(Key::new([3; 32]), config, own_address, random, 0)
    }

    /// Of a secondary server with a lower address
    fn hear_other_server(group: &mut Group) {
        let beacon = [0, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0];
        accept(group, &beacon);
        assert_eq!(group.others(100).count(), 1);
    }

    /// Written out, as the servers of a group are not updated at the same moment
    #[test]
    fn default_values() {
        let expected = GroupConfig {
            beacon_interval_ms: 1_000,
            primary_timeout_ms: 10_000,
            election_stagger_ms: 2_000,
            takeover_delay_ms: 300,
            takeover_stagger_ms: 100,
        };
        assert_eq!(GroupConfig::default(), expected);
    }

    #[test]
    fn beacons_are_sent_once_per_interval() {
        let mut group = group(CONFIG);

        assert!(group.advance(0));
        assert!(!group.advance(999));
        assert!(group.advance(1_000));
        assert_eq!(group.next_beacon_at(), 2_000);
    }

    #[test]
    fn takeover_is_delayed_by_servers_with_a_lower_address() {
        let mut group = group(CONFIG);
        assert_eq!(group.answer_at(100), 120);

        hear_other_server(&mut group);

        assert_eq!(group.answer_at(100), 123);
    }

    #[test]
    fn election_is_delayed_by_servers_with_a_lower_address() {
        for (has_other_server, elected_at) in [(false, 5_000), (true, 5_070)] {
            let mut group = group(CONFIG);
            if has_other_server {
                hear_other_server(&mut group);
            }

            group.advance(elected_at - 1);
            assert_eq!(group.role(), Role::Secondary);
            group.advance(elected_at);
            assert_eq!(group.role(), Role::Primary);
        }
    }

    #[test]
    fn silent_server_is_gone_after_the_timeout() {
        let mut group = group(CONFIG);
        hear_other_server(&mut group);

        assert!(group.has_company(5_099));
        assert!(!group.has_company(5_100));
    }

    #[test]
    fn timeout_has_to_be_longer_than_the_interval() {
        for (primary_timeout_ms, is_valid) in [(999, false), (1_000, false), (1_001, true)] {
            let config = GroupConfig {
                primary_timeout_ms,
                ..CONFIG
            };
            assert_eq!(config.is_valid(), is_valid);
        }
    }
}
