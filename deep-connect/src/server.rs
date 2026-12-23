use crate::{
    frame::{Context, Direction, Kind, MessageHeader, ReceiveFilter},
    sequence::{random_token, Sequence, Session},
    transport::{Incoming, Outgoing, Transport},
    BlockCipher, Error, Key, MacAddress, NetworkId, Radio, Random,
};

const NO_CHALLENGE: [u8; 8] = [0; 8];

/// A client known to a [`Server`]
#[derive(Debug)]
pub struct Peer {
    client: u8,
    key: Key,
    last: Sequence,
    challenge: [u8; 8],
}

impl Peer {
    pub const fn new(client: u8, key: Key) -> Self {
        Self {
            client,
            key,
            last: Sequence::uninited(),
            challenge: NO_CHALLENGE,
        }
    }

    fn check(&mut self, sequence: Sequence, answered_challenge: [u8; 8]) -> Freshness {
        if sequence.session == self.last.session {
            if sequence.counter <= self.last.counter {
                return Freshness::Replayed;
            }
        } else if self.challenge != NO_CHALLENGE && self.challenge == answered_challenge {
            self.challenge = NO_CHALLENGE;
        } else {
            return Freshness::Unproven;
        }
        self.last = sequence;
        Freshness::Proven
    }

    fn pending_challenge(&mut self, random: &mut impl Random) -> [u8; 8] {
        if self.challenge == NO_CHALLENGE {
            self.challenge = random_token(random);
        }
        self.challenge
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Freshness {
    Proven,
    Replayed,
    /// First frame of a session, might be a replay from before a restart
    Unproven,
}

/// Needed to answer a request, can only be used once
#[derive(Debug)]
pub struct ReplyTo {
    client: u8,
    address: MacAddress,
    session: Session,
    counter: u32,
}

#[derive(Debug)]
pub struct Request {
    pub client: u8,
    pub len: usize,
    pub rssi: i8,
    pub reply_to: ReplyTo,
}

/// Receives the requests of all `peers`.
///
/// Another server with the same peers can decode the same requests, as nothing is negotiated.
pub struct Server<R, C, G, P> {
    transport: Transport<R, C, G>,
    network: NetworkId,
    peers: P,
    sequence: Sequence,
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
        }
    }

    /// Waits for the next request and copies it to `request`. Scans and unproven requests are
    /// answered on the way. A request not fitting into `request` is dropped.
    pub fn receive(
        &mut self,
        request: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<Request>, Error<R::Error>> {
        let deadline = self.transport.deadline(timeout_ms);
        let filter = ReceiveFilter {
            network: self.network,
            client: None,
        };
        loop {
            let peers = self.peers.as_mut();
            let incoming =
                self.transport
                    .receive(deadline, &filter, Direction::ToServer, None, |client| {
                        peers
                            .iter()
                            .find(|peer| peer.client == client)
                            .map(|peer| &peer.key)
                    })?;
            let Some(incoming) = incoming else {
                return Ok(None);
            };
            if self.is_fresh_request(&incoming)? {
                let payload = self.transport.payload(&incoming);
                let Some(target) = request.get_mut(..payload.len()) else {
                    continue;
                };
                target.copy_from_slice(payload);
                return Ok(Some(Request {
                    client: incoming.header.client,
                    len: payload.len(),
                    rssi: incoming.rssi,
                    reply_to: reply_to(&incoming),
                }));
            }
        }
    }

    pub fn respond(&mut self, reply_to: ReplyTo, response: &[u8]) -> Result<(), Error<R::Error>> {
        self.transmit(&reply_to, Kind::Response, response)
    }

    /// Answers everything besides fresh requests on its own
    fn is_fresh_request(&mut self, incoming: &Incoming) -> Result<bool, Error<R::Error>> {
        let Some(peer) = find_peer(self.peers.as_mut(), incoming.header.client) else {
            return Ok(false);
        };
        let freshness = peer.check(incoming.header.sequence, incoming.message.reference);
        let challenge = match (freshness, incoming.message.kind) {
            (Freshness::Proven, Kind::Request) => return Ok(true),
            (Freshness::Proven, Kind::Hello) => NO_CHALLENGE,
            (Freshness::Unproven, _) => peer.pending_challenge(&mut self.transport.random),
            _ => return Ok(false),
        };
        self.welcome(incoming, challenge)?;
        Ok(false)
    }

    fn welcome(&mut self, incoming: &Incoming, challenge: [u8; 8]) -> Result<(), Error<R::Error>> {
        let mut payload = [0; 9];
        payload[0] = self.transport.radio.channel()?;
        payload[1..].copy_from_slice(&challenge);
        self.transmit(&reply_to(incoming), Kind::Welcome, &payload)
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
        let mut reference = [0; 8];
        reference[..4].copy_from_slice(&reply_to.counter.to_be_bytes());
        let outgoing = Outgoing {
            receiver: reply_to.address,
            network: self.network,
            client: reply_to.client,
            message: MessageHeader { kind, reference },
            payload,
        };
        self.sequence = self.sequence.next(&mut self.transport.random);
        let context = Context {
            key: &peer.key,
            direction: Direction::ToClient,
            client_session: reply_to.session,
        };
        self.transport.send(&context, self.sequence, &outgoing)
    }
}

fn find_peer(peers: &mut [Peer], client: u8) -> Option<&mut Peer> {
    peers.iter_mut().find(|peer| peer.client == client)
}

fn reply_to(incoming: &Incoming) -> ReplyTo {
    ReplyTo {
        client: incoming.header.client,
        address: incoming.header.sender,
        session: incoming.header.sequence.session,
        counter: incoming.header.sequence.counter,
    }
}
