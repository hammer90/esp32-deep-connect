//! Layout of the frames: a non-QoS 802.11 data frame outside of a distribution system, carrying
//! the IEEE 802 local experimental EtherType, so other stations ignore it like any foreign network.

use core::{num::NonZeroU8, ops::Range};

use crate::{
    ccm::{self, Nonce, NONCE_LEN, TAG_LEN},
    sequence::{Sequence, Session},
    BlockCipher, Key, MacAddress, NetworkId,
};

/// Limit of `esp_wifi_80211_tx`
pub const MAX_FRAME_LEN: usize = 1500;

pub(crate) const BROADCAST: MacAddress = [0xff; 6];

const FRAME_CONTROL: [u8; 2] = [0x08, 0x00];
const SNAP_HEADER: [u8; 8] = [0xaa, 0xaa, 0x03, 0, 0, 0, 0x88, 0xb5];

/// The bytes before are the retry flag and the duration, both are set by the hardware
pub(crate) const UNCHANGED_BY_REPETITION: usize = 4;

const ADDRESSES: Range<usize> = 4..22;
const RECEIVER: Range<usize> = 4..10;
const SENDER: Range<usize> = 10..16;
const NETWORK: Range<usize> = 16..21;
const CLIENT: usize = 21;
#[cfg(any(test, feature = "simulation"))]
pub(crate) const SEQUENCE_CONTROL: Range<usize> = 22..24;
const SNAP: Range<usize> = 24..32;
const SESSION: Range<usize> = 32..40;
const COUNTER: Range<usize> = 40..44;
const SEALED: usize = 44;

const MESSAGE_HEADER_LEN: usize = 9;
const MIN_FRAME_LEN: usize = SEALED + MESSAGE_HEADER_LEN + TAG_LEN;

/// Longest response or part of a request, nothing is split automatically
pub const MAX_PAYLOAD_LEN: usize = MAX_FRAME_LEN - MIN_FRAME_LEN;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Direction {
    ToServer = 1,
    ToClient = 2,
    BetweenServers = 3,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Kind {
    Hello = 1,
    Request = 2,
    Welcome = 3,
    Response = 4,
    Beacon = 5,
    PartialResponse = 6,
    FirstRequestPart = 7,
    MiddleRequestPart = 8,
    LastRequestPart = 9,
}

/// Position within a request, the counters of all its parts are consecutive
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct RequestPart {
    pub is_first: bool,
    pub is_last: bool,
}

impl Kind {
    fn from_byte(byte: u8) -> Option<Self> {
        [
            Self::Hello,
            Self::Request,
            Self::Welcome,
            Self::Response,
            Self::Beacon,
            Self::PartialResponse,
            Self::FirstRequestPart,
            Self::MiddleRequestPart,
            Self::LastRequestPart,
        ]
        .into_iter()
        .find(|kind| *kind as u8 == byte)
    }

    pub fn from_request_part(part: RequestPart) -> Self {
        match (part.is_first, part.is_last) {
            (true, true) => Self::Request,
            (true, false) => Self::FirstRequestPart,
            (false, false) => Self::MiddleRequestPart,
            (false, true) => Self::LastRequestPart,
        }
    }

    pub fn request_part(self) -> Option<RequestPart> {
        let (is_first, is_last) = match self {
            Self::Request => (true, true),
            Self::FirstRequestPart => (true, false),
            Self::MiddleRequestPart => (false, false),
            Self::LastRequestPart => (false, true),
            _ => return None,
        };
        Some(RequestPart { is_first, is_last })
    }
}

/// Cheap check to drop foreign frames before they are queued or decrypted
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct ReceiveFilter {
    pub network: NetworkId,
    /// `None` accepts the frames of all clients
    pub client: Option<NonZeroU8>,
}

impl ReceiveFilter {
    pub fn accepts(&self, frame: &[u8]) -> bool {
        const FLAGS_SET_BY_HARDWARE: u8 = 0b0011_1000;

        (MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame.len())
            && [frame[0], frame[1] & !FLAGS_SET_BY_HARDWARE] == FRAME_CONTROL
            && frame[NETWORK] == *self.network.as_bytes()
            && self
                .client
                .is_none_or(|client| client.get() == frame[CLIENT])
            && frame[SNAP] == SNAP_HEADER
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Header {
    pub receiver: MacAddress,
    pub sender: MacAddress,
    pub network: NetworkId,
    pub client: u8,
    pub sequence: Sequence,
}

impl Header {
    /// The frame has to be accepted by a [`ReceiveFilter`] before
    pub fn read(frame: &[u8], network: NetworkId) -> Self {
        Self {
            receiver: array(&frame[RECEIVER]),
            sender: array(&frame[SENDER]),
            network,
            client: frame[CLIENT],
            sequence: Sequence {
                session: array(&frame[SESSION]),
                counter: u32::from_be_bytes(array(&frame[COUNTER])),
            },
        }
    }

    fn write(&self, frame: &mut [u8]) {
        frame[..SEALED].fill(0);
        frame[..FRAME_CONTROL.len()].copy_from_slice(&FRAME_CONTROL);
        frame[RECEIVER].copy_from_slice(&self.receiver);
        frame[SENDER].copy_from_slice(&self.sender);
        frame[NETWORK].copy_from_slice(self.network.as_bytes());
        frame[CLIENT] = self.client;
        frame[SNAP].copy_from_slice(&SNAP_HEADER);
        frame[SESSION].copy_from_slice(&self.sequence.session);
        frame[COUNTER].copy_from_slice(&self.sequence.counter.to_be_bytes());
    }
}

/// Encrypted start of each frame
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct MessageHeader {
    pub kind: Kind,
    /// To the server: the challenge to answer, to the client: the counter of the request
    pub reference: [u8; 8],
}

impl MessageHeader {
    pub fn answer_to(kind: Kind, counter: u32) -> Self {
        let mut reference = [0; 8];
        reference[..4].copy_from_slice(&counter.to_be_bytes());
        Self { kind, reference }
    }

    pub fn answered_counter(&self) -> u32 {
        u32::from_be_bytes(array(&self.reference[..4]))
    }

    fn read(plain: &[u8]) -> Option<Self> {
        Some(Self {
            kind: Kind::from_byte(plain[0])?,
            reference: array(&plain[1..MESSAGE_HEADER_LEN]),
        })
    }

    fn write(&self, plain: &mut [u8]) {
        plain[0] = self.kind as u8;
        plain[1..MESSAGE_HEADER_LEN].copy_from_slice(&self.reference);
    }
}

/// What a frame is authenticated with besides its own content
pub(crate) struct Context<'a> {
    pub key: &'a Key,
    pub direction: Direction,
    /// Session of the client the frame belongs to, none between servers
    pub client_session: Session,
}

impl Context<'_> {
    fn nonce(&self, frame: &[u8]) -> Nonce {
        let mut nonce = [0; NONCE_LEN];
        nonce[0] = self.direction as u8;
        nonce[1..].copy_from_slice(&frame[SESSION.start..COUNTER.end]);
        nonce
    }

    fn associated_data(&self, frame: &[u8]) -> [u8; ADDRESSES.end - ADDRESSES.start + 8] {
        let mut associated_data = [0; ADDRESSES.end - ADDRESSES.start + 8];
        let (addresses, client_session) =
            associated_data.split_at_mut(ADDRESSES.end - ADDRESSES.start);
        addresses.copy_from_slice(&frame[ADDRESSES]);
        client_session.copy_from_slice(&self.client_session);
        associated_data
    }

    /// Returns the length of the frame, `payload` is limited to [`MAX_PAYLOAD_LEN`]
    pub fn seal(
        &self,
        cipher: &mut impl BlockCipher,
        header: &Header,
        message: &MessageHeader,
        payload: &[u8],
        frame: &mut [u8; MAX_FRAME_LEN],
    ) -> usize {
        header.write(frame);
        let nonce = self.nonce(frame);
        let associated_data = self.associated_data(frame);
        let sealed = &mut frame[SEALED..];
        let (plain, tag) = sealed.split_at_mut(MESSAGE_HEADER_LEN + payload.len());
        message.write(plain);
        plain[MESSAGE_HEADER_LEN..].copy_from_slice(payload);
        tag[..TAG_LEN].copy_from_slice(&ccm::seal(
            cipher,
            self.key,
            &nonce,
            &associated_data,
            plain,
        ));
        MIN_FRAME_LEN + payload.len()
    }

    /// Returns the location of the payload in the frame, which has to be accepted by a
    /// [`ReceiveFilter`] before
    pub fn open(
        &self,
        cipher: &mut impl BlockCipher,
        frame: &mut [u8],
    ) -> Option<(MessageHeader, Range<usize>)> {
        let nonce = self.nonce(frame);
        let associated_data = self.associated_data(frame);
        let plain_end = frame.len() - TAG_LEN;
        let (plain, tag) = frame[SEALED..].split_at_mut(plain_end - SEALED);
        if !ccm::open(cipher, self.key, &nonce, &associated_data, plain, tag) {
            return None;
        }
        Some((
            MessageHeader::read(plain)?,
            SEALED + MESSAGE_HEADER_LEN..plain_end,
        ))
    }
}

pub(crate) fn array<const N: usize>(slice: &[u8]) -> [u8; N] {
    let mut array = [0; N];
    array.copy_from_slice(slice);
    array
}

/// Not authentic, but accepted by a [`ReceiveFilter`]
#[cfg(test)]
pub(crate) fn example_frame(network: NetworkId, client: u8, counter: u32) -> Vec<u8> {
    let mut frame = vec![counter as u8; MIN_FRAME_LEN + 10];
    let header = Header {
        receiver: BROADCAST,
        sender: [client; 6],
        network,
        client,
        sequence: Sequence {
            session: [client; 8],
            counter,
        },
    };
    header.write(&mut frame);
    frame
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::simulation::SoftwareAes;

    const KEY: Key = Key::new([3; 32]);
    const NETWORK_ID: NetworkId = NetworkId::new([2, 1, 2, 3, 4]);

    fn context(direction: Direction, client_session: Session) -> Context<'static> {
        Context {
            key: &KEY,
            direction,
            client_session,
        }
    }

    fn header() -> Header {
        Header {
            receiver: BROADCAST,
            sender: [2; 6],
            network: NETWORK_ID,
            client: 7,
            sequence: Sequence {
                session: [4; 8],
                counter: 5,
            },
        }
    }

    fn message() -> MessageHeader {
        MessageHeader {
            kind: Kind::Request,
            reference: [6; 8],
        }
    }

    fn sealed(payload: &[u8]) -> Vec<u8> {
        let mut frame = [0; MAX_FRAME_LEN];
        let len = context(Direction::ToServer, [4; 8]).seal(
            &mut SoftwareAes,
            &header(),
            &message(),
            payload,
            &mut frame,
        );
        frame[..len].to_vec()
    }

    #[test]
    fn looks_like_an_ordinary_data_frame() {
        let frame = sealed(b"payload");

        assert_eq!(frame[..4], [0x08, 0, 0, 0]);
        assert_eq!(frame[4..10], [0xff; 6]);
        assert_eq!(frame[10..16], [2; 6]);
        assert_eq!(frame[16..22], [2, 1, 2, 3, 4, 7]);
        assert_eq!(frame[24..32], [0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0xb5]);
        assert!(!frame.windows(7).any(|window| window == b"payload"));
    }

    #[test]
    fn open_restores_sealed_frame() {
        let mut frame = sealed(b"payload");

        assert_eq!(Header::read(&frame, NETWORK_ID), header());
        let (opened, payload) = context(Direction::ToServer, [4; 8])
            .open(&mut SoftwareAes, &mut frame)
            .unwrap();
        assert_eq!(opened, message());
        assert_eq!(&frame[payload], b"payload");
    }

    /// Calculated by another implementation, as clients and servers with other versions rely on it
    #[test]
    fn beacon_frame_never_changes() {
        #[rustfmt::skip]
        let expected = [
            0x08, 0x00, 0x00, 0x00,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0x02, 0x02, 0x02, 0x02, 0x02, 0x02,
            0x02, 0x01, 0x02, 0x03, 0x04, 0x00,
            0x00, 0x00,
            0xaa, 0xaa, 0x03, 0x00, 0x00, 0x00, 0x88, 0xb5,
            0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04,
            0x00, 0x00, 0x00, 0x05,
            0x84, 0x81, 0x5f, 0xbc, 0xbd, 0xda, 0xc2, 0x1c, 0x77,
            0xd9, 0xe7, 0x54, 0xa4, 0x60, 0x7b, 0x97,
            0xac, 0xc7, 0x99, 0x60, 0xa9, 0xd2, 0xdc, 0x7b,
        ];
        let context = context(Direction::BetweenServers, [0; 8]);
        let header = Header {
            client: 0,
            ..header()
        };
        let message = MessageHeader::answer_to(Kind::Beacon, 0);

        let mut frame = [0; MAX_FRAME_LEN];
        let len = context.seal(&mut SoftwareAes, &header, &message, b"payload", &mut frame);
        assert_eq!(frame[..len], expected);

        let mut received = expected;
        assert_eq!(Header::read(&received, NETWORK_ID), header);
        let (opened, payload) = context.open(&mut SoftwareAes, &mut received).unwrap();
        assert_eq!(opened, message);
        assert_eq!(&received[payload], b"payload");
    }

    #[test]
    fn message_header_never_changes() {
        for (kind, byte) in [
            (Kind::Hello, 1),
            (Kind::Request, 2),
            (Kind::Welcome, 3),
            (Kind::Response, 4),
            (Kind::Beacon, 5),
            (Kind::PartialResponse, 6),
            (Kind::FirstRequestPart, 7),
            (Kind::MiddleRequestPart, 8),
            (Kind::LastRequestPart, 9),
        ] {
            let expected = [byte, 1, 2, 3, 4, 0, 0, 0, 0];
            let message = MessageHeader::answer_to(kind, 0x01020304);

            let mut plain = [0; MESSAGE_HEADER_LEN];
            message.write(&mut plain);

            assert_eq!(plain, expected);
            assert_eq!(MessageHeader::read(&expected), Some(message));
        }
    }

    #[test]
    fn largest_payload_fills_the_frame() {
        assert_eq!(sealed(&[1; MAX_PAYLOAD_LEN]).len(), MAX_FRAME_LEN);
    }

    #[test]
    fn frame_is_bound_to_direction_and_client_session() {
        for context in [
            context(Direction::ToClient, [4; 8]),
            context(Direction::ToServer, [5; 8]),
        ] {
            assert_eq!(
                context.open(&mut SoftwareAes, &mut sealed(b"payload")),
                None
            );
        }
    }

    #[test]
    fn frame_is_bound_to_its_addresses() {
        for index in ADDRESSES {
            let mut frame = sealed(b"payload");
            frame[index] ^= 1;
            assert_eq!(
                context(Direction::ToServer, [4; 8]).open(&mut SoftwareAes, &mut frame),
                None
            );
        }
    }

    #[test]
    fn filter_accepts_own_network_only() {
        let filter = ReceiveFilter {
            network: NETWORK_ID,
            client: None,
        };
        let frame = sealed(b"payload");
        assert!(filter.accepts(&frame));

        assert!(!filter.accepts(&frame[..MIN_FRAME_LEN - 1]));
        assert!(!filter.accepts(&[]));
        for index in [0, 1, 16, 24] {
            let mut foreign = frame.clone();
            foreign[index] ^= 0x40;
            assert!(!filter.accepts(&foreign));
        }
    }

    #[test]
    fn filter_accepts_retransmission_by_hardware() {
        let filter = ReceiveFilter {
            network: NETWORK_ID,
            client: None,
        };
        let mut frame = sealed(b"payload");
        frame[1] |= 0x08;

        assert!(filter.accepts(&frame));
    }

    #[test]
    fn filter_accepts_selected_client_only() {
        let accepts = |client| {
            ReceiveFilter {
                network: NETWORK_ID,
                client: NonZeroU8::new(client),
            }
            .accepts(&sealed(b"payload"))
        };

        assert!(accepts(7));
        assert!(!accepts(8));
    }
}
