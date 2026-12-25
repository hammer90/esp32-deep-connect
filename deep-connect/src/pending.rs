//! Fresh requests which are not passed to the application yet, so further frames can be received
//! while a secondary server waits for the responses of the primary one.

use crate::{
    server::{ReplyTo, Request},
    MAX_PAYLOAD_LEN,
};

/// Memory for a single request of any length, see [`Server::new`](crate::Server::new)
#[derive(Debug)]
pub struct RequestBuffer {
    pending: Option<PendingRequest>,
    payload: [u8; MAX_PAYLOAD_LEN],
}

impl RequestBuffer {
    pub const fn new() -> Self {
        Self {
            pending: None,
            payload: [0; MAX_PAYLOAD_LEN],
        }
    }
}

impl Default for RequestBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct PendingRequest {
    arrival: u64,
    reply_to: ReplyTo,
    len: usize,
    rssi: i8,
    /// The other servers have time for their response until then
    answer_at: u64,
    is_left_to_others: bool,
}

pub(crate) struct PendingRequests<Q> {
    buffers: Q,
    arrivals: u64,
}

impl<Q: AsMut<[RequestBuffer]>> PendingRequests<Q> {
    pub fn new(mut buffers: Q) -> Self {
        assert!(
            !buffers.as_mut().is_empty(),
            "at least one request buffer is needed"
        );
        Self {
            buffers,
            arrivals: 0,
        }
    }

    /// Needs a free buffer, see [`PendingRequests::make_room`]
    pub fn push(&mut self, reply_to: ReplyTo, payload: &[u8], rssi: i8, answer_at: u64) {
        let mut buffers = self.buffers.as_mut().iter_mut();
        let Some(buffer) = buffers.find(|buffer| buffer.pending.is_none()) else {
            return;
        };
        buffer.payload[..payload.len()].copy_from_slice(payload);
        buffer.pending = Some(PendingRequest {
            arrival: self.arrivals,
            reply_to,
            len: payload.len(),
            rssi,
            answer_at,
            is_left_to_others: false,
        });
        self.arrivals += 1;
    }

    pub fn is_empty(&mut self) -> bool {
        self.requests().next().is_none()
    }

    pub fn next_answer_at(&mut self) -> Option<u64> {
        self.requests().map(|request| request.answer_at).min()
    }

    /// Another server answered this request, so the client does not wait for the responses to its
    /// earlier ones anymore. As a server answers one request after the other, it gets time for the
    /// remaining ones until `next_answer_at`.
    pub fn settle(&mut self, client: u8, counter: u32, next_answer_at: u64) {
        let mut is_replay = true;
        for request in self.requests() {
            let is_answered =
                request.reply_to.client == client && request.reply_to.counter <= counter;
            if is_answered && !request.is_left_to_others {
                request.is_left_to_others = true;
                is_replay = false;
            }
        }
        if is_replay {
            return;
        }
        for request in self.requests() {
            request.answer_at = request.answer_at.max(next_answer_at);
        }
    }

    /// Returns the oldest request if all buffers are in use, even if it is too early to answer it,
    /// because receiving another one is more important.
    pub fn make_room(&mut self, now: u64, target: &mut [u8]) -> Option<Request> {
        let mut buffers = self.buffers.as_mut().iter();
        if buffers.any(|buffer| buffer.pending.is_none()) {
            return None;
        }
        if let Some(oldest) = self.requests().min_by_key(|request| request.arrival) {
            oldest.is_left_to_others |= now < oldest.answer_at;
        }
        self.take_first(|_| true, target)
    }

    pub fn take_settled(&mut self, target: &mut [u8]) -> Option<Request> {
        self.take_first(|request| request.is_left_to_others, target)
    }

    /// The response of another server might be among the received frames, so handle them before
    pub fn take_unanswered(&mut self, now: u64, target: &mut [u8]) -> Option<Request> {
        self.take_first(|request| request.answer_at <= now, target)
    }

    fn requests(&mut self) -> impl Iterator<Item = &mut PendingRequest> {
        self.buffers
            .as_mut()
            .iter_mut()
            .filter_map(|buffer| buffer.pending.as_mut())
    }

    /// Drops the ones not fitting into `target`
    fn take_first(
        &mut self,
        matches: impl Fn(&PendingRequest) -> bool,
        target: &mut [u8],
    ) -> Option<Request> {
        loop {
            let buffer = self
                .buffers
                .as_mut()
                .iter_mut()
                .filter(|buffer| buffer.pending.as_ref().is_some_and(&matches))
                .min_by_key(|buffer| buffer.pending.as_ref().map(|request| request.arrival))?;
            let request = buffer.pending.take()?;
            if let Some(target) = target.get_mut(..request.len) {
                target.copy_from_slice(&buffer.payload[..request.len]);
                return Some(Request {
                    client: request.reply_to.client,
                    len: request.len,
                    rssi: request.rssi,
                    reply_to: (!request.is_left_to_others).then_some(request.reply_to),
                });
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const BUFFERS: usize = 4;

    type Pending = PendingRequests<[RequestBuffer; BUFFERS]>;

    /// The payload of each request is its counter
    fn push(pending: &mut Pending, client: u8, counter: u8, answer_at: u64) {
        let reply_to = ReplyTo {
            client,
            address: [client; 6],
            session: [client; 8],
            counter: counter.into(),
        };
        pending.push(reply_to, &[counter], 0, answer_at);
    }

    fn pending(requests: &[(u8, u8, u64)]) -> Pending {
        let mut pending = PendingRequests::new([const { RequestBuffer::new() }; BUFFERS]);
        for &(client, counter, answer_at) in requests {
            push(&mut pending, client, counter, answer_at);
        }
        pending
    }

    /// Client, counter and whether the request has to be answered
    type Summary = Option<(u8, u8, bool)>;

    fn summary(take: impl FnOnce(&mut [u8]) -> Option<Request>) -> Summary {
        let mut payload = [0; 1];
        take(&mut payload).map(|request| (request.client, payload[0], request.reply_to.is_some()))
    }

    fn unanswered(pending: &mut Pending, now: u64) -> Summary {
        summary(|target| pending.take_unanswered(now, target))
    }

    fn settled(pending: &mut Pending) -> Summary {
        summary(|target| pending.take_settled(target))
    }

    fn made_room(pending: &mut Pending, now: u64) -> Summary {
        summary(|target| pending.make_room(now, target))
    }

    #[test]
    fn unanswered_requests_are_returned_at_their_own_time() {
        let mut pending = pending(&[(1, 5, 300), (2, 6, 310)]);

        assert_eq!(pending.next_answer_at(), Some(300));
        assert_eq!(unanswered(&mut pending, 299), None);
        assert_eq!(unanswered(&mut pending, 300), Some((1, 5, true)));
        assert_eq!(unanswered(&mut pending, 300), None);
        assert_eq!(pending.next_answer_at(), Some(310));
        assert_eq!(unanswered(&mut pending, 310), Some((2, 6, true)));
        assert!(pending.is_empty());
    }

    #[test]
    fn response_leaves_more_time_for_the_remaining_requests() {
        let mut pending = pending(&[(1, 5, 300), (2, 5, 310)]);

        pending.settle(1, 5, 500);

        assert_eq!(settled(&mut pending), Some((1, 5, false)));
        assert_eq!(settled(&mut pending), None);
        assert_eq!(pending.next_answer_at(), Some(500));
    }

    #[test]
    fn response_settles_earlier_requests_of_the_same_client_only() {
        let mut pending = pending(&[(1, 4, 300), (2, 4, 300), (1, 5, 300), (1, 6, 300)]);

        pending.settle(1, 5, 300);

        assert_eq!(settled(&mut pending), Some((1, 4, false)));
        assert_eq!(settled(&mut pending), Some((1, 5, false)));
        assert_eq!(settled(&mut pending), None);
        assert_eq!(unanswered(&mut pending, 300), Some((2, 4, true)));
        assert_eq!(unanswered(&mut pending, 300), Some((1, 6, true)));
    }

    #[test]
    fn replayed_response_does_not_delay_the_answers() {
        let mut pending = pending(&[(1, 5, 300)]);

        pending.settle(1, 4, 500);
        pending.settle(2, 5, 500);

        assert_eq!(pending.next_answer_at(), Some(300));
    }

    #[test]
    fn oldest_request_makes_room_if_all_buffers_are_in_use() {
        let mut pending = pending(&[(1, 0, 300), (1, 1, 300), (1, 2, 300)]);
        assert_eq!(made_room(&mut pending, 299), None);
        push(&mut pending, 1, 3, 300);

        assert_eq!(made_room(&mut pending, 299), Some((1, 0, false)));
        assert_eq!(made_room(&mut pending, 299), None);
        assert_eq!(settled(&mut pending), None);
    }

    #[test]
    fn order_is_kept_if_buffers_are_used_again() {
        let mut pending = pending(&[(1, 0, 300), (1, 1, 300), (1, 2, 300), (1, 3, 300)]);

        for counter in 0..20 {
            assert_eq!(made_room(&mut pending, 300), Some((1, counter, true)));
            push(&mut pending, 1, counter + 4, 300);
        }
    }

    #[test]
    fn request_not_fitting_into_the_target_is_dropped() {
        let mut pending = pending(&[(1, 5, 300)]);

        assert!(pending.take_unanswered(300, &mut []).is_none());

        assert!(pending.is_empty());
    }

    #[test]
    #[should_panic(expected = "at least one request buffer")]
    fn missing_buffers_are_refused() {
        PendingRequests::new([]);
    }
}
