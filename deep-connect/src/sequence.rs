use crate::Random;

pub type Session = [u8; 8];

pub const NO_SESSION: Session = [0; 8];

/// Random bytes, whoever repeats them proves that a frame is not a recorded one
pub type Challenge = [u8; 8];

pub const NO_CHALLENGE: Challenge = [0; 8];

/// Every frame of a sender uses another pair of session and counter, which makes its nonce unique.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Sequence {
    pub session: Session,
    pub counter: u32,
}

impl Sequence {
    pub const fn uninited() -> Self {
        Self {
            session: NO_SESSION,
            counter: 0,
        }
    }

    pub fn next(self, random: &mut impl Random) -> Self {
        match self.counter.checked_add(1) {
            Some(counter) if self.session != NO_SESSION => Self {
                session: self.session,
                counter,
            },
            _ => Self {
                session: random_token(random),
                counter: 1,
            },
        }
    }
}

/// Never returns zeros only, as they stand for a missing token
pub fn random_token(random: &mut impl Random) -> [u8; 8] {
    let mut token = [0; 8];
    while token == [0; 8] {
        random.fill(&mut token);
    }
    token
}

/// Each token consists of the same byte, which is increased with the next one
#[cfg(test)]
pub struct CountingRandom(pub u8);

#[cfg(test)]
impl Random for CountingRandom {
    fn fill(&mut self, buffer: &mut [u8]) {
        buffer.fill(self.0);
        self.0 += 1;
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn first_frame_starts_a_session() {
        let next = Sequence::uninited().next(&mut CountingRandom(0));

        assert_eq!(
            next,
            Sequence {
                session: [1; 8],
                counter: 1
            }
        );
    }

    #[test]
    fn session_is_kept() {
        let sequence = Sequence {
            session: [9; 8],
            counter: 41,
        };

        assert_eq!(
            sequence.next(&mut CountingRandom(1)),
            Sequence {
                session: [9; 8],
                counter: 42
            }
        );
    }

    #[test]
    fn exhausted_counter_starts_another_session() {
        let sequence = Sequence {
            session: [9; 8],
            counter: u32::MAX,
        };

        assert_eq!(
            sequence.next(&mut CountingRandom(1)),
            Sequence {
                session: [1; 8],
                counter: 1
            }
        );
    }
}
