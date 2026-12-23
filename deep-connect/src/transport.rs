use core::{fmt, ops::Range};

use crate::{
    frame::{Context, Direction, Header, MessageHeader, ReceiveFilter, MAX_PAYLOAD_LEN},
    sequence::{Sequence, Session},
    BlockCipher, Key, MacAddress, NetworkId, Radio, Random, MAX_FRAME_LEN,
};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Error<E> {
    Radio(E),
    /// A successful scan is needed first
    UnknownChannel,
    /// Longer than [`MAX_PAYLOAD_LEN`]
    PayloadTooLong,
}

impl<E> From<E> for Error<E> {
    fn from(error: E) -> Self {
        Self::Radio(error)
    }
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Radio(error) => write!(f, "radio: {}", error),
            Self::UnknownChannel => f.write_str("the channel of the server is unknown"),
            Self::PayloadTooLong => f.write_str("payload too long"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> core::error::Error for Error<E> {}

pub(crate) struct Outgoing<'a> {
    pub receiver: MacAddress,
    pub network: NetworkId,
    pub client: u8,
    pub message: MessageHeader,
    pub payload: &'a [u8],
}

pub(crate) struct Incoming {
    pub header: Header,
    pub message: MessageHeader,
    pub payload: Range<usize>,
    pub rssi: i8,
}

/// The parts which are the same for both directions
pub(crate) struct Transport<R, C, G> {
    pub radio: R,
    pub cipher: C,
    pub random: G,
    frame: [u8; MAX_FRAME_LEN],
}

impl<R: Radio, C: BlockCipher, G: Random> Transport<R, C, G> {
    pub fn new(radio: R, cipher: C, random: G) -> Self {
        Self {
            radio,
            cipher,
            random,
            frame: [0; MAX_FRAME_LEN],
        }
    }

    pub fn payload(&self, incoming: &Incoming) -> &[u8] {
        &self.frame[incoming.payload.clone()]
    }

    pub fn deadline(&self, timeout_ms: u32) -> u64 {
        self.radio.now_ms() + u64::from(timeout_ms)
    }

    pub fn send(
        &mut self,
        context: &Context,
        sequence: Sequence,
        outgoing: &Outgoing,
    ) -> Result<(), Error<R::Error>> {
        if outgoing.payload.len() > MAX_PAYLOAD_LEN {
            return Err(Error::PayloadTooLong);
        }
        let header = Header {
            receiver: outgoing.receiver,
            sender: self.radio.address(),
            network: outgoing.network,
            client: outgoing.client,
            sequence,
        };
        let len = context.seal(
            &mut self.cipher,
            &header,
            &outgoing.message,
            outgoing.payload,
            &mut self.frame,
        );
        Ok(self.radio.send(&self.frame[..len])?)
    }

    /// Returns the next authentic frame. `client_session` is `None` for frames sent to the server,
    /// as they bring it along.
    pub fn receive<'k>(
        &mut self,
        deadline: u64,
        filter: &ReceiveFilter,
        direction: Direction,
        client_session: Option<Session>,
        key_of: impl Fn(u8) -> Option<&'k Key>,
    ) -> Result<Option<Incoming>, R::Error> {
        loop {
            let remaining = deadline.saturating_sub(self.radio.now_ms());
            let Some(received) = self
                .radio
                .receive(&mut self.frame, remaining.try_into().unwrap_or(u32::MAX))?
            else {
                return Ok(None);
            };
            let Some(frame) = self.frame.get_mut(..received.len) else {
                continue;
            };
            if !filter.accepts(frame) {
                continue;
            }
            let header = Header::read(frame, filter.network);
            let Some(key) = key_of(header.client) else {
                continue;
            };
            let context = Context {
                key,
                direction,
                client_session: client_session.unwrap_or(header.sequence.session),
            };
            if let Some((message, payload)) = context.open(&mut self.cipher, frame) {
                return Ok(Some(Incoming {
                    header,
                    message,
                    payload,
                    rssi: received.rssi,
                }));
            }
        }
    }
}
