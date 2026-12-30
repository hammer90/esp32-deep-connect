use core::marker::PhantomData;

use crate::{
    frame::{Context, Direction, Kind, MessageHeader, ReceiveFilter, RequestPart, BROADCAST},
    sequence::{Challenge, NO_CHALLENGE, NO_SESSION},
    transport::{Deadline, Incoming, Outgoing, Transport},
    BlockCipher, ClientState, Credentials, Error, FrameQueue, MacAddress, Radio, Random,
    MAX_PAYLOAD_LEN,
};

const CHANNELS: core::ops::RangeInclusive<u8> = 1..=13;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Response {
    pub len: usize,
    pub rssi: i8,
    /// Not the last one, see [`Server::respond_partially`](crate::Server::respond_partially)
    pub is_partial: bool,
}

enum Answer {
    Response(Response),
    /// The request has to be repeated to prove the session
    Challenge,
}

/// Sends requests on the last known channel and waits for their responses.
///
/// Only responses to requests of the same instance are accepted, so create a new one per wake up.
///
/// A client stays in the thread which created it:
///
/// ```compile_fail,E0277
/// fn assert_send<T: Send>() {}
///
/// fn move_to_another_thread<R: Send, C: Send, G: Send>() {
///     assert_send::<deep_connect::Client<R, C, G>>();
/// }
/// ```
///
/// The compiler can't detect clients of several threads which share a [`ClientState`], never do
/// that.
pub struct Client<'s, R, C, G> {
    transport: Transport<R, C, G>,
    credentials: Credentials,
    state: &'s ClientState,
    challenge: Challenge,
    /// Counter of the oldest request which can still be answered
    oldest_pending: u32,
    /// Counter of the last frame answered by a `Welcome`, as each of them is accepted once
    last_welcomed: u32,
    /// Neither `Send` nor `Sync`, as the update of `state` is not atomic
    bound_to_thread: PhantomData<*const ()>,
}

impl<'s, R: Radio, C: BlockCipher, G: Random> Client<'s, R, C, G> {
    /// Fails if `frames` is already used by another client or server.
    pub fn new(
        radio: R,
        cipher: C,
        random: G,
        credentials: Credentials,
        state: &'s ClientState,
        frames: &'static FrameQueue,
    ) -> Result<Self, Error<R::Error>> {
        let filter = ReceiveFilter {
            network: credentials.network,
            client: Some(credentials.client),
        };
        Ok(Self {
            transport: Transport::new(radio, cipher, random, filter, frames)?,
            credentials,
            state,
            challenge: NO_CHALLENGE,
            oldest_pending: next_counter(state),
            last_welcomed: 0,
            bound_to_thread: PhantomData,
        })
    }

    pub fn is_channel_known(&self) -> bool {
        self.state.channel().is_some()
    }

    /// Sends the request on the last known channel and waits for the response, `None` if there was
    /// none in time. Nothing is repeated because of a lost frame, that is up to the caller.
    ///
    /// A server which does not know the session of this client, e.g. after a restart of one of
    /// them, asks for a proof that the request is not a replay, it is sent again then.
    ///
    /// The timeout includes the time to send the request. It is only exceeded by the last steps
    /// started before, so sending the request or decrypting a single frame.
    ///
    /// The late response to an earlier request might arrive now, `discard_earlier_responses` tells
    /// what to do with it:
    /// - `true` for a new request: only its own response is returned. The requests before are given
    ///   up for good, also for all following calls.
    /// - `false` for another try: the response to one of the requests before is returned as well, as
    ///   long as it is not given up. The caller can't tell which one is answered.
    ///
    /// A response not fitting into `response` is lost and reported as [`Error::ResponseTooLong`], as
    /// another try would not help.
    ///
    /// Use [`Client::next_response`] after a [partial](Response::is_partial) one.
    pub fn exchange(
        &mut self,
        request: &[u8],
        response: &mut [u8],
        timeout_ms: u32,
        discard_earlier_responses: bool,
    ) -> Result<Option<Response>, Error<R::Error>> {
        self.exchange_parts(&[request], response, timeout_ms, discard_earlier_responses)
    }

    /// Like [`Client::exchange`] for a request which does not fit into a single frame, each part is
    /// limited to [`MAX_PAYLOAD_LEN`].
    ///
    /// The server returns the joined parts as a single request, or nothing if one of them got lost.
    /// It needs a [`RequestBuffer`](crate::RequestBuffer) for each part.
    pub fn exchange_parts(
        &mut self,
        parts: &[&[u8]],
        response: &mut [u8],
        timeout_ms: u32,
        discard_earlier_responses: bool,
    ) -> Result<Option<Response>, Error<R::Error>> {
        if discard_earlier_responses {
            self.oldest_pending = next_counter(self.state);
        }
        let deadline = self.transport.deadline(timeout_ms);
        self.send_parts(parts)?;
        loop {
            match self.receive_answer(response, deadline)? {
                Some(Answer::Challenge) => self.send_parts(parts)?,
                Some(Answer::Response(response)) => return Ok(Some(response)),
                None => return Ok(None),
            }
        }
    }

    /// Waits for the response following a [partial](Response::is_partial) one, a timeout of 0 never
    /// returns any.
    pub fn next_response(
        &mut self,
        response: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<Response>, Error<R::Error>> {
        let deadline = self.transport.deadline(timeout_ms);
        loop {
            match self.receive_answer(response, deadline)? {
                // kept for the next request
                Some(Answer::Challenge) => {}
                Some(Answer::Response(response)) => return Ok(Some(response)),
                None => return Ok(None),
            }
        }
    }

    /// Looks for a server on all channels, waiting up to `dwell_ms` on each of them, and remembers
    /// its channel. Returns `None` and keeps the last known channel if there was no answer.
    ///
    /// Responses to earlier requests are still accepted afterwards, but the ones arriving during the
    /// scan get lost.
    pub fn scan(&mut self, dwell_ms: u32) -> Result<Option<u8>, Error<R::Error>> {
        let known = self.state.channel();
        let others = CHANNELS.filter(|channel| Some(*channel) != known);
        for channel in known.into_iter().chain(others) {
            // the regulatory domain might forbid some of the channels
            if self.tune_to(channel).is_err() {
                continue;
            }
            self.transmit(BROADCAST, Kind::Hello, &[])?;
            let deadline = self.transport.deadline(dwell_ms);
            while let Some(incoming) = self.next_answer(deadline)? {
                if incoming.message.kind == Kind::Welcome {
                    self.accept_welcome(&incoming);
                    return Ok(self.state.channel());
                }
            }
        }
        Ok(None)
    }

    fn send_parts(&mut self, parts: &[&[u8]]) -> Result<(), Error<R::Error>> {
        if parts.is_empty() {
            return Err(Error::NoRequestPart);
        }
        if parts.iter().any(|part| part.len() > MAX_PAYLOAD_LEN) {
            return Err(Error::PayloadTooLong);
        }
        let channel = self.state.channel().ok_or(Error::UnknownChannel)?;
        self.tune_to(channel)?;
        let server = self.state.server().unwrap_or(BROADCAST);
        for (index, part) in parts.iter().enumerate() {
            let kind = Kind::from_request_part(RequestPart {
                is_first: index == 0,
                is_last: index + 1 == parts.len(),
            });
            self.transmit(server, kind, part)?;
        }
        Ok(())
    }

    fn receive_answer(
        &mut self,
        response: &mut [u8],
        deadline: u64,
    ) -> Result<Option<Answer>, Error<R::Error>> {
        while let Some(incoming) = self.next_answer(deadline)? {
            match incoming.message.kind {
                Kind::Welcome => {
                    self.accept_welcome(&incoming);
                    if self.challenge != NO_CHALLENGE {
                        return Ok(Some(Answer::Challenge));
                    }
                }
                kind @ (Kind::Response | Kind::PartialResponse) => {
                    let is_partial = kind == Kind::PartialResponse;
                    if is_partial {
                        self.forget_requests_before(&incoming);
                    } else {
                        self.settle(&incoming);
                    }
                    if let Some(channel) = self.state.channel() {
                        // another server might have taken over
                        self.state.set_server(channel, incoming.header.sender);
                    }
                    let payload = self.transport.payload(&incoming);
                    let target = response
                        .get_mut(..payload.len())
                        .ok_or(Error::ResponseTooLong)?;
                    target.copy_from_slice(payload);
                    return Ok(Some(Answer::Response(Response {
                        len: payload.len(),
                        rssi: incoming.rssi,
                        is_partial,
                    })));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    fn tune_to(&mut self, channel: u8) -> Result<(), R::Error> {
        // might be changed by others, as all instances share the hardware
        if self.transport.radio.channel()? != channel {
            self.transport.radio.set_channel(channel)?;
        }
        Ok(())
    }

    fn transmit(
        &mut self,
        receiver: MacAddress,
        kind: Kind,
        payload: &[u8],
    ) -> Result<(), Error<R::Error>> {
        let outgoing = Outgoing {
            receiver,
            network: self.credentials.network,
            client: self.credentials.client.get(),
            message: MessageHeader {
                kind,
                reference: self.challenge,
            },
            payload,
        };
        let previous = self.state.sequence();
        let sequence = previous.next(&mut self.transport.random);
        self.state.set_sequence(sequence);
        if sequence.session != previous.session {
            self.oldest_pending = sequence.counter;
            self.last_welcomed = 0;
        }
        let context = Context {
            key: &self.credentials.key,
            direction: Direction::ToServer,
            client_session: sequence.session,
        };
        self.transport.send(&context, sequence, &outgoing)
    }

    /// Returns the next frame answering one of the pending requests
    fn next_answer(&mut self, deadline: u64) -> Result<Option<Incoming>, R::Error> {
        let session = self.state.sequence().session;
        if session == NO_SESSION {
            return Ok(None);
        }
        loop {
            let incoming = self.transport.receive(Deadline::Strict(deadline), |_| {
                Some(Context {
                    key: &self.credentials.key,
                    direction: Direction::ToClient,
                    client_session: session,
                })
            })?;
            match incoming {
                Some(incoming) if !self.is_expected(&incoming.message) => {}
                incoming => return Ok(incoming),
            }
        }
    }

    fn is_expected(&self, message: &MessageHeader) -> bool {
        let counter = message.answered_counter();
        let is_repeated = message.kind == Kind::Welcome && counter <= self.last_welcomed;
        counter >= self.oldest_pending && !is_repeated
    }

    fn settle(&mut self, incoming: &Incoming) {
        self.forget_requests_before(incoming);
        self.oldest_pending = self.oldest_pending.saturating_add(1);
    }

    /// Keeps the request answered by `incoming` pending, but none of the earlier ones
    fn forget_requests_before(&mut self, incoming: &Incoming) {
        self.oldest_pending = incoming.message.answered_counter();
        self.challenge = NO_CHALLENGE;
    }

    /// The earlier requests stay pending, their responses might just be late
    fn accept_welcome(&mut self, incoming: &Incoming) {
        self.last_welcomed = incoming.message.answered_counter();
        if let [channel, challenge @ ..] = self.transport.payload(incoming) {
            // a strong signal is also received on the neighbouring channels
            self.state.set_server(*channel, incoming.header.sender);
            self.challenge = challenge.try_into().unwrap_or(NO_CHALLENGE);
        }
    }
}

fn next_counter(state: &ClientState) -> u32 {
    state.sequence().counter.saturating_add(1)
}
