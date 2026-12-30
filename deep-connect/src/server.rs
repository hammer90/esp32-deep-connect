use core::num::NonZeroU8;

use crate::{
    frame::{Context, Direction, Kind, MessageHeader, ReceiveFilter, RequestPart, BROADCAST},
    group::{Group, GroupConfig, OtherServer, MAX_BEACON_LEN, SERVERS},
    peer::Freshness,
    pending::{PendingRequests, RequestBuffer, RequestTooLong},
    sequence::{Challenge, Sequence, Session, NO_CHALLENGE},
    transport::{Deadline, Incoming, Outgoing, Transport},
    BlockCipher, Error, FrameQueue, Key, MacAddress, NetworkId, Peer, Radio, Random, Role,
};

/// Ties a response to its request: contains the client, its address and the session and counter of
/// the request, which the client uses to recognize the response.
///
/// Returned by [`Server::receive`] and consumed by [`Server::respond`], as a request has a single
/// (last) response. Drop it to leave the request unanswered.
#[derive(Debug)]
pub struct ReplyTo {
    pub(crate) client: NonZeroU8,
    pub(crate) address: MacAddress,
    pub(crate) session: Session,
    pub(crate) counter: u32,
}

impl ReplyTo {
    fn new(client: NonZeroU8, incoming: &Incoming) -> Self {
        Self {
            client,
            address: incoming.header.sender,
            session: incoming.header.sequence.session,
            counter: incoming.header.sequence.counter,
        }
    }
}

#[derive(Debug)]
pub struct Request {
    pub client: NonZeroU8,
    pub len: usize,
    pub rssi: i8,
    /// Has to be passed to [`Server::respond`] to answer this request, `None` if the answer is up to
    /// another server of the group
    pub reply_to: Option<ReplyTo>,
}

/// Receives the requests of all `peers`.
///
/// Several servers with the same peers have to form a group, see [`Server::with_group`].
pub struct Server<R, C, G, P, Q> {
    transport: Transport<R, C, G>,
    network: NetworkId,
    peers: P,
    sequence: Sequence,
    group: Option<Group>,
    pending: PendingRequests<Q>,
}

impl<R, C, G, P, Q> Server<R, C, G, P, Q>
where
    R: Radio,
    C: BlockCipher,
    G: Random,
    P: AsMut<[Peer]>,
    Q: AsMut<[RequestBuffer]>,
{
    /// `buffers` keep the requests received by a secondary server of a group while it waits for the
    /// responses of the primary one, so one per client is recommended. If all of them are in use,
    /// the oldest request is returned early. A single buffer is sufficient without a group.
    /// Requests sent with [`Client::exchange_parts`](crate::Client::exchange_parts) need one for each part,
    /// so add some for them.
    ///
    /// `frames` keeps everything received between two calls of [`Server::receive`], so it needs a
    /// buffer for each frame which might arrive while the application is busy with a request.
    ///
    /// Fails without any buffer, if several `peers` have the same id or if `frames` is already used
    /// by another client or server.
    pub fn new(
        radio: R,
        cipher: C,
        random: G,
        network: NetworkId,
        mut peers: P,
        buffers: Q,
        frames: &'static FrameQueue,
    ) -> Result<Self, Error<R::Error>> {
        if let Some(client) = find_duplicate_id(peers.as_mut()) {
            return Err(Error::DuplicateClientId(client));
        }
        let filter = ReceiveFilter {
            network,
            client: None,
        };
        Ok(Self {
            transport: Transport::new(radio, cipher, random, filter, frames)?,
            network,
            peers,
            sequence: Sequence::uninited(),
            group: None,
            pending: PendingRequests::new(buffers).ok_or(Error::NoRequestBuffer)?,
        })
    }

    /// Shares the clients with all servers on the same channel using this key, up to
    /// [`MAX_SERVERS`](crate::MAX_SERVERS).
    ///
    /// Starts as [`Role::Secondary`]. The servers find out on their own which of them is the
    /// primary one, but only while [`Server::receive`] is called regularly.
    ///
    /// Fails if `beacon_interval_ms` is not shorter than `primary_timeout_ms`.
    pub fn with_group(mut self, key: Key, config: GroupConfig) -> Result<Self, Error<R::Error>> {
        if !config.is_valid() {
            return Err(Error::InvalidConfig);
        }
        let Transport { radio, random, .. } = &mut self.transport;
        let (address, now) = (radio.address(), radio.now_ms());
        self.group = Some(Group::new(key, config, address, random, now));
        Ok(self)
    }

    /// Might be changed by each call of [`Server::receive`], always [`Role::Primary`] without a
    /// group.
    pub fn role(&self) -> Role {
        self.group.as_ref().map_or(Role::Primary, Group::role)
    }

    /// Tells the other servers of the group something about this one with each of its beacons, e.g.
    /// how to reach it by other means. Replaces the previous announcement, does nothing without a
    /// group.
    ///
    /// Fails if it is longer than [`MAX_ANNOUNCEMENT_LEN`](crate::MAX_ANNOUNCEMENT_LEN).
    pub fn announce(&mut self, announcement: &[u8]) -> Result<(), Error<R::Error>> {
        let group = self.group.as_mut();
        if group.is_none_or(|group| group.announce(announcement)) {
            Ok(())
        } else {
            Err(Error::PayloadTooLong)
        }
    }

    /// The other servers of the group heard within [`GroupConfig::primary_timeout_ms`]
    pub fn other_servers(&self) -> impl Iterator<Item = OtherServer<'_>> {
        let now = self.transport.radio.now_ms();
        self.group.iter().flat_map(move |group| group.others(now))
    }

    /// Waits for the next request and copies it to `request`. Scans and unproven requests are
    /// answered on the way. The length of a request sent in parts is only limited by the number of
    /// buffers. One not fitting into `request` is lost and reported as [`Error::RequestTooLong`], the
    /// next call continues with the following ones.
    ///
    /// A secondary server returns a request as soon as it is answered by another one. This might
    /// exceed the timeout by the time the primary server has for its answer.
    pub fn receive(
        &mut self,
        request: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<Request>, Error<R::Error>> {
        let deadline = self.transport.deadline(timeout_ms);
        loop {
            self.attend_group()?;
            if let Some(settled) = self.pending.take_settled(request) {
                return into_received(settled);
            }
            let next_result_at = self.pending.next_answer_at().unwrap_or(deadline);
            let next_beacon_at = self.group.as_ref().map(Group::next_beacon_at);
            let wait_until =
                next_beacon_at.map_or(next_result_at, |beacon| beacon.min(next_result_at));
            if let Some(incoming) = self.next_frame(wait_until)? {
                if let Some(oldest) = self.handle(&incoming, request)? {
                    return into_received(oldest);
                }
                continue;
            }
            let now = self.transport.radio.now_ms();
            if let Some(unanswered) = self.pending.take_unanswered(now, request) {
                return into_received(unanswered);
            }
            if now >= deadline && self.pending.is_empty() {
                return Ok(None);
            }
        }
    }

    /// Sends one of several independent responses to the same request, the last one has to be sent
    /// with [`Server::respond`]. Each of them might get lost, and they are not numbered: it is up to
    /// the application to recognize missing or repeated ones by their content.
    pub fn respond_partially(
        &mut self,
        reply_to: &ReplyTo,
        response: &[u8],
    ) -> Result<(), Error<R::Error>> {
        self.transmit(reply_to, Kind::PartialResponse, response)
    }

    /// Answers the request `reply_to` was returned with, there is no other way to reach a client.
    /// Nothing tells whether the response arrived, the client has to repeat its request if not.
    ///
    /// Fails if `reply_to` was returned by a server with other clients.
    pub fn respond(&mut self, reply_to: ReplyTo, response: &[u8]) -> Result<(), Error<R::Error>> {
        self.transmit(&reply_to, Kind::Response, response)
    }

    /// Returns another request if it had to make room for this one
    fn handle(
        &mut self,
        incoming: &Incoming,
        request: &mut [u8],
    ) -> Result<Option<Result<Request, RequestTooLong>>, Error<R::Error>> {
        let Some(client) = NonZeroU8::new(incoming.header.client) else {
            return Ok(None);
        };
        let now = self.transport.radio.now_ms();
        let answer_at = self
            .group
            .as_ref()
            .map_or(now, |group| group.answer_at(now));
        if incoming.direction == Direction::ToClient {
            if matches!(
                incoming.message.kind,
                Kind::Response | Kind::PartialResponse
            ) {
                let counter = incoming.message.answered_counter();
                self.pending.settle(client, counter, answer_at);
            }
            return Ok(None);
        }
        let Some(part) = self.fresh_request_part(client, incoming)? else {
            return Ok(None);
        };
        let reply_to = ReplyTo::new(client, incoming);
        let Some(position) = self.pending.position_of(&reply_to, part) else {
            return Ok(None);
        };
        let oldest = self.pending.make_room(now, position, request);
        self.pending.push(
            reply_to,
            position,
            self.transport.payload(incoming),
            incoming.rssi,
            answer_at,
        );
        Ok(oldest)
    }

    /// Returns the next frame of a client or of another server to a client
    fn next_frame(&mut self, deadline: u64) -> Result<Option<Incoming>, Error<R::Error>> {
        loop {
            let peers = &*self.peers.as_mut();
            let group = self.group.as_ref();
            let deadline = Deadline::AfterQueue(deadline);
            let incoming = self.transport.receive(deadline, |header| {
                if let Some(group) = group.filter(|_| header.client == SERVERS) {
                    return Some(group.context());
                }
                let peer = peers
                    .iter()
                    .find(|peer| peer.client.get() == header.client)?;
                let is_sent_by_server = group.is_some_and(|group| group.contains(header.sender));
                let (direction, client_session) = if is_sent_by_server {
                    (Direction::ToClient, peer.state.session())
                } else {
                    (Direction::ToServer, header.sequence.session)
                };
                Some(Context {
                    key: &peer.key,
                    direction,
                    client_session,
                })
            })?;
            match incoming {
                Some(incoming) if incoming.direction == Direction::BetweenServers => {
                    self.accept_beacon(&incoming)
                }
                incoming => return Ok(incoming),
            }
        }
    }

    /// Answers everything besides fresh requests on its own
    fn fresh_request_part(
        &mut self,
        client: NonZeroU8,
        incoming: &Incoming,
    ) -> Result<Option<RequestPart>, Error<R::Error>> {
        let role = self.role();
        let part = incoming.message.kind.request_part();
        // a single answer is sufficient for all parts, as the client sends all of them again
        let is_answered_later = part.is_some_and(|part| !part.is_last);
        let Some(peer) = find_peer(self.peers.as_mut(), client) else {
            return Ok(None);
        };
        let freshness = peer
            .state
            .check(incoming.header.sequence, incoming.message.reference);
        match (freshness, incoming.message.kind, role) {
            (Freshness::Proven, _, _) if part.is_some() => return Ok(part),
            (Freshness::Unproven, _, _) if is_answered_later => {}
            (Freshness::Proven, Kind::Hello, Role::Primary) => {
                self.welcome(client, incoming, NO_CHALLENGE)?
            }
            (Freshness::Unproven, _, Role::Primary) => {
                let challenge = peer.state.pending_challenge(&mut self.transport.random);
                self.share_challenge(client)?;
                self.welcome(client, incoming, challenge)?;
            }
            _ => {}
        }
        Ok(None)
    }

    fn welcome(
        &mut self,
        client: NonZeroU8,
        incoming: &Incoming,
        challenge: Challenge,
    ) -> Result<(), Error<R::Error>> {
        let mut payload = [0; 9];
        payload[0] = self.transport.radio.channel()?;
        payload[1..].copy_from_slice(&challenge);
        self.transmit(&ReplyTo::new(client, incoming), Kind::Welcome, &payload)
    }

    fn transmit(
        &mut self,
        reply_to: &ReplyTo,
        kind: Kind,
        payload: &[u8],
    ) -> Result<(), Error<R::Error>> {
        let Some(peer) = find_peer(self.peers.as_mut(), reply_to.client) else {
            return Err(Error::UnknownClient);
        };
        let outgoing = Outgoing {
            receiver: reply_to.address,
            network: self.network,
            client: reply_to.client.get(),
            message: MessageHeader::answer_to(kind, reply_to.counter),
            payload,
        };
        let context = Context {
            key: &peer.key,
            direction: Direction::ToClient,
            client_session: reply_to.session,
        };
        self.sequence = self.sequence.next(&mut self.transport.random);
        self.transport.send(&context, self.sequence, &outgoing)
    }

    fn attend_group(&mut self) -> Result<(), Error<R::Error>> {
        let now = self.transport.radio.now_ms();
        let Some(group) = self.group.as_mut() else {
            return Ok(());
        };
        if !group.advance(now) {
            return Ok(());
        }
        let mut beacon = [0; MAX_BEACON_LEN];
        let len = group.write_beacon(self.peers.as_mut(), &mut beacon);
        self.broadcast(&beacon[..len])
    }

    /// The other servers need the challenge before it is answered by the client
    fn share_challenge(&mut self, client: NonZeroU8) -> Result<(), Error<R::Error>> {
        let now = self.transport.radio.now_ms();
        let Some(group) = self.group.as_ref().filter(|group| group.has_company(now)) else {
            return Ok(());
        };
        let mut beacon = [0; MAX_BEACON_LEN];
        let peer = find_peer(self.peers.as_mut(), client);
        let len = group.write(peer.as_deref().into_iter(), &mut beacon);
        self.broadcast(&beacon[..len])
    }

    fn broadcast(&mut self, beacon: &[u8]) -> Result<(), Error<R::Error>> {
        let Some(group) = &self.group else {
            return Ok(());
        };
        let outgoing = Outgoing {
            receiver: BROADCAST,
            network: self.network,
            client: SERVERS,
            message: MessageHeader::answer_to(Kind::Beacon, 0),
            payload: beacon,
        };
        self.sequence = self.sequence.next(&mut self.transport.random);
        self.transport
            .send(&group.context(), self.sequence, &outgoing)
    }

    fn accept_beacon(&mut self, incoming: &Incoming) {
        let Some(group) = &mut self.group else {
            return;
        };
        let now = self.transport.radio.now_ms();
        let (beacon, random) = self.transport.payload_and_random(incoming);
        for (client, state) in group.accept(&incoming.header, beacon, random, now) {
            let client = NonZeroU8::new(client);
            if let Some(peer) = client.and_then(|client| find_peer(self.peers.as_mut(), client)) {
                peer.state.merge(state);
            }
        }
    }
}

fn into_received<E>(taken: Result<Request, RequestTooLong>) -> Result<Option<Request>, Error<E>> {
    taken
        .map(Some)
        .map_err(|RequestTooLong { client, len }| Error::RequestTooLong { client, len })
}

fn find_peer(peers: &mut [Peer], client: NonZeroU8) -> Option<&mut Peer> {
    peers.iter_mut().find(|peer| peer.client == client)
}

fn find_duplicate_id(peers: &[Peer]) -> Option<NonZeroU8> {
    let mut ids = peers.iter().map(|peer| peer.client).enumerate();
    ids.find(|(index, id)| peers[..*index].iter().any(|peer| peer.client == *id))
        .map(|(_, id)| id)
}
