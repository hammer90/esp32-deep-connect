use core::{fmt, num::NonZeroU8, ops::Range};

use crate::{
    frame::{Context, Direction, Header, MessageHeader, ReceiveFilter, MAX_PAYLOAD_LEN},
    queue::{FrameQueue, Inbox},
    sequence::Sequence,
    BlockCipher, MacAddress, NetworkId, Radio, Random, MAX_FRAME_LEN,
};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Error<E> {
    Radio(E),
    /// A successful scan is needed first
    UnknownChannel,
    /// Longer than [`MAX_PAYLOAD_LEN`], or [`MAX_ANNOUNCEMENT_LEN`](crate::MAX_ANNOUNCEMENT_LEN)
    /// for an announcement
    PayloadTooLong,
    /// The buffer of the caller is too short for a response, which is lost
    ResponseTooLong,
    /// The buffer of the caller is too short for a request, which is lost
    RequestTooLong {
        client: NonZeroU8,
        len: usize,
    },
    /// A request consists of at least one part, which might be empty
    NoRequestPart,
    /// See [`Server::with_group`](crate::Server::with_group)
    InvalidConfig,
    /// A server needs at least one [`RequestBuffer`](crate::RequestBuffer)
    NoRequestBuffer,
    /// Several [`Peer`](crate::Peer)s of a server have this id, only one of them could be reached
    DuplicateClientId(NonZeroU8),
    /// The [`ReplyTo`](crate::ReplyTo) was returned by a server with other clients
    UnknownClient,
    /// The [`FrameQueue`] belongs to another client or server
    FrameQueueInUse,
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
            Self::ResponseTooLong => f.write_str("the buffer is too short for the response"),
            Self::RequestTooLong { client, len } => write!(
                f,
                "the buffer is too short for the request of client {} with {} bytes",
                client, len
            ),
            Self::NoRequestPart => f.write_str("a request needs at least one part"),
            Self::InvalidConfig => f.write_str("invalid timing of the group"),
            Self::NoRequestBuffer => f.write_str("at least one request buffer is needed"),
            Self::DuplicateClientId(client) => {
                write!(f, "the client id {} is used more than once", client)
            }
            Self::UnknownClient => f.write_str("the client does not belong to this server"),
            Self::FrameQueueInUse => {
                f.write_str("the frame queue is already used by another client or server")
            }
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
    pub direction: Direction,
    pub header: Header,
    pub message: MessageHeader,
    pub payload: Range<usize>,
    pub rssi: i8,
}

/// What happens to the frames still in the queue when the time is over
#[derive(Debug, Clone, Copy)]
pub(crate) enum Deadline {
    /// They stay there, so a flood of useless frames does not extend the timeout
    Strict(u64),
    /// They are processed before
    AfterQueue(u64),
}

/// The parts which are the same for both directions
pub(crate) struct Transport<R, C, G> {
    pub radio: R,
    pub cipher: C,
    pub random: G,
    frame: [u8; MAX_FRAME_LEN],
    filter: ReceiveFilter,
    inbox: Inbox,
}

impl<R: Radio, C: BlockCipher, G: Random> Transport<R, C, G> {
    pub fn new(
        mut radio: R,
        cipher: C,
        random: G,
        filter: ReceiveFilter,
        frames: &'static FrameQueue,
    ) -> Result<Self, Error<R::Error>> {
        let inbox = Inbox::open(frames, &filter).ok_or(Error::FrameQueueInUse)?;
        radio.deliver_to(frames);
        Ok(Self {
            radio,
            cipher,
            random,
            frame: [0; MAX_FRAME_LEN],
            filter,
            inbox,
        })
    }

    pub fn payload(&self, incoming: &Incoming) -> &[u8] {
        &self.frame[incoming.payload.clone()]
    }

    pub fn payload_and_random(&mut self, incoming: &Incoming) -> (&[u8], &mut G) {
        (&self.frame[incoming.payload.clone()], &mut self.random)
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

    /// Returns the next authentic frame, the ones without a context are dropped
    pub fn receive<'k>(
        &mut self,
        deadline: Deadline,
        context_of: impl Fn(&Header) -> Option<Context<'k>>,
    ) -> Result<Option<Incoming>, R::Error> {
        let (Deadline::Strict(end) | Deadline::AfterQueue(end)) = deadline;
        loop {
            let remaining = end.saturating_sub(self.radio.now_ms());
            if remaining == 0 && matches!(deadline, Deadline::Strict(_)) {
                return Ok(None);
            }
            let Some(received) = self.inbox.pop(&mut self.frame) else {
                if remaining == 0 {
                    return Ok(None);
                }
                let timeout_ms = remaining.try_into().unwrap_or(u32::MAX);
                self.radio.wait(self.inbox.frames(), timeout_ms)?;
                continue;
            };
            let Some(frame) = self.frame.get_mut(..received.len) else {
                continue;
            };
            if !self.filter.accepts(frame) {
                continue;
            }
            let header = Header::read(frame, self.filter.network);
            let Some(context) = context_of(&header) else {
                continue;
            };
            if let Some((message, payload)) = context.open(&mut self.cipher, frame) {
                return Ok(Some(Incoming {
                    direction: context.direction,
                    header,
                    message,
                    payload,
                    rssi: received.rssi,
                }));
            }
        }
    }
}
