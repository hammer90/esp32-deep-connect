use core::sync::atomic::{AtomicU32, Ordering};

use crate::{sequence::Sequence, MacAddress};

const NO_CHANNEL: u32 = 0;

/// What a [`Client`](crate::Client) has to remember while its hardware sleeps, e.g. a `static` in
/// the RTC memory of an ESP32.
///
/// It must either survive completely or start again as [`ClientState::uninited`], an outdated copy
/// (e.g. restored from flash) would reuse nonces.
///
/// It is only `Sync` to be usable as a `static`. Clients in different threads must not share it, as
/// they would reuse nonces as well.
#[derive(Debug)]
pub struct ClientState {
    session: [AtomicU32; 2],
    counter: AtomicU32,
    channel: AtomicU32,
    server: [AtomicU32; 2],
}

impl ClientState {
    pub const fn uninited() -> Self {
        Self {
            session: [const { AtomicU32::new(0) }; 2],
            counter: AtomicU32::new(0),
            channel: AtomicU32::new(NO_CHANNEL),
            server: [const { AtomicU32::new(0) }; 2],
        }
    }

    /// State for the same client in a [derived](crate::NetworkId::derived) network of the same
    /// server, which is reached without a scan. Everything else is independent of this state.
    pub fn derived(&self) -> Self {
        let derived = Self::uninited();
        if let (Some(channel), Some(server)) = (self.channel(), self.server()) {
            derived.set_server(channel, server);
        }
        derived
    }

    /// Channel of the last answer
    pub fn channel(&self) -> Option<u8> {
        self.channel
            .load(Ordering::Relaxed)
            .try_into()
            .ok()
            .filter(|&channel| u32::from(channel) != NO_CHANNEL)
    }

    /// Address of the server which sent the last answer
    pub fn server(&self) -> Option<MacAddress> {
        let [a, b, c, d, e, f, is_known, _] = load_bytes(&self.server);
        (is_known != 0).then_some([a, b, c, d, e, f])
    }

    pub(crate) fn set_server(&self, channel: u8, [a, b, c, d, e, f]: MacAddress) {
        self.channel.store(channel.into(), Ordering::Relaxed);
        store_bytes(&self.server, [a, b, c, d, e, f, 1, 0]);
    }

    pub(crate) fn sequence(&self) -> Sequence {
        Sequence {
            session: load_bytes(&self.session),
            counter: self.counter.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_sequence(&self, sequence: Sequence) {
        store_bytes(&self.session, sequence.session);
        self.counter.store(sequence.counter, Ordering::Relaxed);
    }
}

fn load_bytes(source: &[AtomicU32; 2]) -> [u8; 8] {
    let [a, b, c, d] = source[0].load(Ordering::Relaxed).to_ne_bytes();
    let [e, f, g, h] = source[1].load(Ordering::Relaxed).to_ne_bytes();
    [a, b, c, d, e, f, g, h]
}

fn store_bytes(target: &[AtomicU32; 2], [a, b, c, d, e, f, g, h]: [u8; 8]) {
    target[0].store(u32::from_ne_bytes([a, b, c, d]), Ordering::Relaxed);
    target[1].store(u32::from_ne_bytes([e, f, g, h]), Ordering::Relaxed);
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn uninited_knows_nothing() {
        let state = ClientState::uninited();

        assert_eq!(state.channel(), None);
        assert_eq!(state.server(), None);
        assert_eq!(state.sequence(), Sequence::uninited());
    }

    #[test]
    fn values_are_kept() {
        let state = ClientState::uninited();
        let sequence = Sequence {
            session: [1, 2, 3, 4, 5, 6, 7, 8],
            counter: 9,
        };

        state.set_server(13, [1, 2, 3, 4, 5, 6]);
        state.set_sequence(sequence);

        assert_eq!(state.channel(), Some(13));
        assert_eq!(state.server(), Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(state.sequence(), sequence);
    }

    #[test]
    fn derived_knows_the_server_but_no_session() {
        let state = ClientState::uninited();
        state.set_server(13, [1, 2, 3, 4, 5, 6]);
        state.set_sequence(Sequence {
            session: [1, 2, 3, 4, 5, 6, 7, 8],
            counter: 9,
        });

        let derived = state.derived();

        assert_eq!(derived.channel(), Some(13));
        assert_eq!(derived.server(), Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(derived.sequence(), Sequence::uninited());
    }

    #[test]
    fn derived_of_uninited_knows_nothing() {
        let derived = ClientState::uninited().derived();

        assert_eq!(derived.channel(), None);
        assert_eq!(derived.server(), None);
    }
}
