use crate::{
    frame::{Context, Direction, Kind, MessageHeader, ReceiveFilter, BROADCAST},
    group::{Group, MAX_BEACON_LEN, SERVERS},
    peer::Freshness,
    sequence::{Challenge, Sequence, Session, NO_CHALLENGE},
    transport::{Incoming, Outgoing, Transport},
    BlockCipher, Error, Key, MacAddress, NetworkId, Peer, Radio, Random, Role,
};

/// Needed to answer a request, can only be used once
#[derive(Debug)]
pub struct ReplyTo {
    client: u8,
    address: MacAddress,
    session: Session,
    counter: u32,
}

impl ReplyTo {
    fn new(incoming: &Incoming) -> Self {
        Self {
            client: incoming.header.client,
            address: incoming.header.sender,
            session: incoming.header.sequence.session,
            counter: incoming.header.sequence.counter,
        }
    }

    fn is_settled_by(&self, incoming: &Incoming) -> bool {
        incoming.message.kind == Kind::Response
            && incoming.header.client == self.client
            && incoming.message.answered_counter() == self.counter
    }
}

#[derive(Debug)]
pub struct Request {
    pub client: u8,
    pub len: usize,
    pub rssi: i8,
    /// `None` if the answer is up to another server of the group
    pub reply_to: Option<ReplyTo>,
}

/// Receives the requests of all `peers`.
///
/// Several servers with the same peers have to form a group, see [`Server::with_group`].
pub struct Server<R, C, G, P> {
    transport: Transport<R, C, G>,
    network: NetworkId,
    peers: P,
    sequence: Sequence,
    group: Option<Group>,
    /// A fresh request which is still in the buffer of `transport`
    postponed: Option<Incoming>,
}

impl<R, C, G, P> Server<R, C, G, P>
where
    R: Radio,
    C: BlockCipher,
    G: Random,
    P: AsMut<[Peer]>,
{
    pub fn new(radio: R, cipher: C, random: G, network: NetworkId, peers: P) -> Self {
        Self {
            transport: Transport::new(radio, cipher, random),
            network,
            peers,
            sequence: Sequence::uninited(),
            group: None,
            postponed: None,
        }
    }

    /// Shares the clients with all servers on the same channel using this key, up to
    /// [`MAX_SERVERS`](crate::MAX_SERVERS). The client id 0 is reserved then.
    ///
    /// Starts as [`Role::Secondary`]. The servers find out on their own which of them is the
    /// primary one, but only while [`Server::receive`] is called regularly.
    pub fn with_group(mut self, key: Key) -> Self {
        let Transport { radio, random, .. } = &mut self.transport;
        self.group = Some(Group::new(key, radio.address(), random, radio.now_ms()));
        self
    }

    /// Might be changed by each call of [`Server::receive`], always [`Role::Primary`] without a
    /// group.
    pub fn role(&self) -> Role {
        self.group.as_ref().map_or(Role::Primary, Group::role)
    }

    /// Waits for the next request and copies it to `request`. Scans and unproven requests are
    /// answered on the way. A request not fitting into `request` is dropped.
    ///
    /// A secondary server returns a request as soon as it is answered by another one. This might
    /// exceed the timeout by the time the primary server has for its answer.
    pub fn receive(
        &mut self,
        request: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<Request>, Error<R::Error>> {
        let deadline = self.transport.deadline(timeout_ms);
        while let Some(incoming) = self.next_request(deadline)? {
            let payload = self.transport.payload(&incoming);
            let len = payload.len();
            let Some(target) = request.get_mut(..len) else {
                continue;
            };
            target.copy_from_slice(payload);
            let reply_to = ReplyTo::new(&incoming);
            let is_left_to_others =
                self.role() == Role::Secondary && self.is_left_to_others(&reply_to)?;
            return Ok(Some(Request {
                client: incoming.header.client,
                len,
                rssi: incoming.rssi,
                reply_to: (!is_left_to_others).then_some(reply_to),
            }));
        }
        Ok(None)
    }

    pub fn respond(&mut self, reply_to: ReplyTo, response: &[u8]) -> Result<(), Error<R::Error>> {
        self.transmit(&reply_to, Kind::Response, response)
    }

    fn next_request(&mut self, deadline: u64) -> Result<Option<Incoming>, Error<R::Error>> {
        if let Some(incoming) = self.postponed.take() {
            return Ok(Some(incoming));
        }
        loop {
            self.attend_group()?;
            let next_beacon_at = self.group.as_ref().map(Group::next_beacon_at);
            let wait_until = next_beacon_at.map_or(deadline, |beacon| beacon.min(deadline));
            match self.next_frame(wait_until)? {
                Some(incoming) => {
                    if self.is_fresh_request(&incoming)? {
                        return Ok(Some(incoming));
                    }
                }
                None if self.transport.radio.now_ms() >= deadline => return Ok(None),
                None => {}
            }
        }
    }

    /// Waits for the response of the primary server
    fn is_left_to_others(&mut self, reply_to: &ReplyTo) -> Result<bool, Error<R::Error>> {
        let Some(group) = &self.group else {
            return Ok(false);
        };
        let delay_ms = group.takeover_delay_ms(self.transport.radio.now_ms());
        let deadline = self.transport.deadline(delay_ms);
        while let Some(incoming) = self.next_frame(deadline)? {
            if reply_to.is_settled_by(&incoming) {
                return Ok(true);
            }
            if self.is_fresh_request(&incoming)? {
                // receiving both requests is more important than answering this one
                self.postponed = Some(incoming);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns the next frame of a client or of another server to a client
    fn next_frame(&mut self, deadline: u64) -> Result<Option<Incoming>, Error<R::Error>> {
        let filter = ReceiveFilter {
            network: self.network,
            client: None,
        };
        loop {
            let peers = &*self.peers.as_mut();
            let group = self.group.as_ref();
            let incoming = self.transport.receive(deadline, &filter, |header| {
                if let Some(group) = group.filter(|_| header.client == SERVERS) {
                    return Some(group.context());
                }
                let peer = peers.iter().find(|peer| peer.client == header.client)?;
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
    fn is_fresh_request(&mut self, incoming: &Incoming) -> Result<bool, Error<R::Error>> {
        if incoming.direction != Direction::ToServer {
            return Ok(false);
        }
        let role = self.role();
        let Some(peer) = find_peer(self.peers.as_mut(), incoming.header.client) else {
            return Ok(false);
        };
        let freshness = peer
            .state
            .check(incoming.header.sequence, incoming.message.reference);
        match (freshness, incoming.message.kind, role) {
            (Freshness::Proven, Kind::Request, _) => return Ok(true),
            (Freshness::Proven, Kind::Hello, Role::Primary) => {
                self.welcome(incoming, NO_CHALLENGE)?
            }
            (Freshness::Unproven, _, Role::Primary) => {
                let challenge = peer.state.pending_challenge(&mut self.transport.random);
                self.share_challenge(incoming.header.client)?;
                self.welcome(incoming, challenge)?;
            }
            _ => {}
        }
        Ok(false)
    }

    fn welcome(
        &mut self,
        incoming: &Incoming,
        challenge: Challenge,
    ) -> Result<(), Error<R::Error>> {
        let mut payload = [0; 9];
        payload[0] = self.transport.radio.channel()?;
        payload[1..].copy_from_slice(&challenge);
        self.transmit(&ReplyTo::new(incoming), Kind::Welcome, &payload)
    }

    fn transmit(
        &mut self,
        reply_to: &ReplyTo,
        kind: Kind,
        payload: &[u8],
    ) -> Result<(), Error<R::Error>> {
        let Some(peer) = find_peer(self.peers.as_mut(), reply_to.client) else {
            return Ok(());
        };
        let outgoing = Outgoing {
            receiver: reply_to.address,
            network: self.network,
            client: reply_to.client,
            message: MessageHeader::answer_to(kind, reply_to.counter),
            payload,
        };
        let context = Context {
            key: &peer.key,
            direction: Direction::ToClient,
            client_session: reply_to.session,
        };
        self.postponed = None;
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
    fn share_challenge(&mut self, client: u8) -> Result<(), Error<R::Error>> {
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
        self.postponed = None;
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
            if let Some(peer) = find_peer(self.peers.as_mut(), client) {
                peer.state.merge(state);
            }
        }
    }
}

fn find_peer(peers: &mut [Peer], client: u8) -> Option<&mut Peer> {
    peers.iter_mut().find(|peer| peer.client == client)
}
