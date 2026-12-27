use crate::{
    frame::array,
    sequence::{random_token, Challenge, Sequence, Session, NO_CHALLENGE},
    Key, Random,
};

/// A client known to a [`Server`](crate::Server)
#[derive(Debug)]
pub struct Peer {
    pub(crate) client: u8,
    pub(crate) key: Key,
    pub(crate) state: PeerState,
}

impl Peer {
    pub const fn new(client: u8, key: Key) -> Self {
        Self {
            client,
            key,
            state: PeerState::uninited(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Freshness {
    Proven,
    Replayed,
    /// First frame of a session, might be a replay from before a restart
    Unproven,
}

/// What a server knows about the session of a client, exchanged between the servers of a group
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct PeerState {
    /// Counts the sessions, so an outdated state is recognized
    generation: u32,
    last: Sequence,
    challenge: Challenge,
}

impl PeerState {
    pub const LEN: usize = 24;

    const fn uninited() -> Self {
        Self {
            generation: 0,
            last: Sequence::uninited(),
            challenge: NO_CHALLENGE,
        }
    }

    pub fn session(&self) -> Session {
        self.last.session
    }

    pub fn check(&mut self, sequence: Sequence, answered_challenge: Challenge) -> Freshness {
        if sequence.session == self.last.session {
            if sequence.counter <= self.last.counter {
                return Freshness::Replayed;
            }
        } else if self.challenge != NO_CHALLENGE && self.challenge == answered_challenge {
            self.challenge = NO_CHALLENGE;
            self.generation = self.generation.wrapping_add(1);
        } else {
            return Freshness::Unproven;
        }
        self.last = sequence;
        Freshness::Proven
    }

    pub fn pending_challenge(&mut self, random: &mut impl Random) -> Challenge {
        if self.challenge == NO_CHALLENGE {
            self.challenge = random_token(random);
        }
        self.challenge
    }

    /// The result does not depend on the order, so all servers end up with the same state
    pub fn merge(&mut self, other: Self) {
        use core::cmp::Ordering::*;

        let age = |state: &Self| (state.generation, state.last.session);
        match age(&other).cmp(&age(self)) {
            Greater => *self = other,
            Equal => {
                self.last.counter = self.last.counter.max(other.last.counter);
                self.challenge = self.challenge.max(other.challenge);
            }
            Less => {}
        }
    }

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..4].copy_from_slice(&self.generation.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.last.counter.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.last.session);
        bytes[16..].copy_from_slice(&self.challenge);
        bytes
    }

    pub fn from_bytes(bytes: &[u8; Self::LEN]) -> Self {
        Self {
            generation: u32::from_be_bytes(array(&bytes[..4])),
            last: Sequence {
                counter: u32::from_be_bytes(array(&bytes[4..8])),
                session: array(&bytes[8..16]),
            },
            challenge: array(&bytes[16..]),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn state(generation: u32, session: u8, counter: u32, challenge: u8) -> PeerState {
        PeerState {
            generation,
            last: Sequence {
                session: [session; 8],
                counter,
            },
            challenge: [challenge; 8],
        }
    }

    fn merged(mut left: PeerState, right: PeerState) -> PeerState {
        left.merge(right);
        left
    }

    #[test]
    fn bytes_never_change() {
        let state = state(0x01020304, 5, 0x06070809, 10);
        let bytes = [
            1, 2, 3, 4, 6, 7, 8, 9, 5, 5, 5, 5, 5, 5, 5, 5, 10, 10, 10, 10, 10, 10, 10, 10,
        ];

        assert_eq!(state.to_bytes(), bytes);
        assert_eq!(PeerState::from_bytes(&bytes), state);
    }

    #[test]
    fn merge_does_not_depend_on_the_order() {
        for (left, right, expected) in [
            (state(1, 9, 9, 9), state(2, 1, 1, 0), state(2, 1, 1, 0)),
            (state(1, 5, 7, 0), state(1, 5, 6, 3), state(1, 5, 7, 3)),
            (state(1, 5, 7, 0), state(1, 6, 1, 0), state(1, 6, 1, 0)),
            (PeerState::uninited(), state(1, 6, 1, 0), state(1, 6, 1, 0)),
        ] {
            assert_eq!(merged(left, right), expected);
            assert_eq!(merged(right, left), expected);
        }
    }

    #[test]
    fn answered_challenge_is_not_restored_by_an_outdated_state() {
        let outdated = state(1, 5, 7, 3);
        let mut current = outdated;
        let next_session = Sequence {
            session: [4; 8],
            counter: 1,
        };
        assert_eq!(current.check(next_session, [3; 8]), Freshness::Proven);
        let proven = current;

        current.merge(outdated);

        assert_eq!(current, proven);
        assert_eq!(current.check(next_session, [3; 8]), Freshness::Replayed);
    }
}
