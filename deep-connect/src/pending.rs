//! Fresh requests which are not passed to the application yet, so further frames can be received
//! while a secondary server waits for the responses of the primary one.

use core::{fmt, num::NonZeroU8};

use crate::{
    frame::RequestPart,
    server::{ReplyTo, Request},
    MAX_PAYLOAD_LEN,
};

/// Memory for a request or for a part of a longer one, see [`Server::new`](crate::Server::new)
pub struct RequestBuffer {
    pending: Option<PendingPart>,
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

/// Without the decrypted payload
impl fmt::Debug for RequestBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestBuffer")
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl Default for RequestBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// The buffer of the caller is too short, the request is dropped
#[derive(Debug)]
pub(crate) struct RequestTooLong {
    pub client: NonZeroU8,
    pub len: usize,
}

/// Where the payload of a frame belongs to
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Position {
    /// Arrival of the request, the same for all of its parts
    request: u64,
    offset: usize,
    is_last: bool,
}

/// The last part stands for the whole request, as it is the one to be answered
#[derive(Debug)]
struct PendingPart {
    position: Position,
    is_complete: bool,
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
    /// Returns `None` without any buffer
    pub fn new(mut buffers: Q) -> Option<Self> {
        let is_usable = !buffers.as_mut().is_empty();
        is_usable.then_some(Self {
            buffers,
            arrivals: 0,
        })
    }

    /// Returns `None` if a preceding part got lost. An incomplete request the client does not
    /// continue is dropped.
    pub fn position_of(&mut self, reply_to: &ReplyTo, part: RequestPart) -> Option<Position> {
        let preceding = self.parts().find(|pending| {
            !pending.is_complete
                && !part.is_first
                && pending.reply_to.client == reply_to.client
                && pending.reply_to.session == reply_to.session
                && pending.reply_to.counter.checked_add(1) == Some(reply_to.counter)
        });
        let preceding = preceding.map(|pending| Position {
            request: pending.position.request,
            offset: pending.position.offset + pending.len,
            is_last: part.is_last,
        });
        let continued = preceding.map(|position| position.request);
        self.drop_parts(|pending| {
            !pending.is_complete
                && pending.reply_to.client == reply_to.client
                && Some(pending.position.request) != continued
        });
        if !part.is_first {
            return preceding;
        }
        self.arrivals += 1;
        Some(Position {
            request: self.arrivals,
            offset: 0,
            is_last: part.is_last,
        })
    }

    /// Needs a free buffer, see [`PendingRequests::make_room`]. Without one, e.g. because of too few
    /// buffers for all parts, the whole request is dropped.
    pub fn push(
        &mut self,
        reply_to: ReplyTo,
        position: Position,
        payload: &[u8],
        rssi: i8,
        answer_at: u64,
    ) {
        let mut buffers = self.buffers.as_mut().iter_mut();
        let Some(buffer) = buffers.find(|buffer| buffer.pending.is_none()) else {
            self.drop_parts(|pending| pending.position.request == position.request);
            return;
        };
        buffer.payload[..payload.len()].copy_from_slice(payload);
        buffer.pending = Some(PendingPart {
            position,
            is_complete: false,
            reply_to,
            len: payload.len(),
            rssi,
            answer_at,
            is_left_to_others: false,
        });
        if position.is_last {
            self.parts()
                .filter(|part| part.position.request == position.request)
                .for_each(|part| part.is_complete = true);
        }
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
    pub fn settle(&mut self, client: NonZeroU8, counter: u32, next_answer_at: u64) {
        // this server missed one of the parts
        self.drop_parts(|part| {
            !part.is_complete && part.reply_to.client == client && part.reply_to.counter <= counter
        });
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
    /// because receiving another one is more important. If there is none, the oldest incomplete
    /// request is dropped, but not the one the frame at `position` belongs to.
    pub fn make_room(
        &mut self,
        now: u64,
        position: Position,
        target: &mut [u8],
    ) -> Option<Result<Request, RequestTooLong>> {
        if self.has_free_buffer() {
            return None;
        }
        if let Some(oldest) = self.requests().min_by_key(|last| last.position.request) {
            oldest.is_left_to_others |= now < oldest.answer_at;
        }
        let oldest = self.take_first(|_| true, target);
        if !self.has_free_buffer() {
            let others = self
                .parts()
                .map(|part| part.position.request)
                .filter(|request| *request != position.request);
            if let Some(oldest) = others.min() {
                self.drop_parts(|part| part.position.request == oldest);
            }
        }
        oldest
    }

    fn has_free_buffer(&mut self) -> bool {
        let mut buffers = self.buffers.as_mut().iter();
        buffers.any(|buffer| buffer.pending.is_none())
    }

    pub fn take_settled(&mut self, target: &mut [u8]) -> Option<Result<Request, RequestTooLong>> {
        self.take_first(|request| request.is_left_to_others, target)
    }

    /// The response of another server might be among the received frames, so handle them before
    pub fn take_unanswered(
        &mut self,
        now: u64,
        target: &mut [u8],
    ) -> Option<Result<Request, RequestTooLong>> {
        self.take_first(|request| request.answer_at <= now, target)
    }

    fn parts(&mut self) -> impl Iterator<Item = &mut PendingPart> {
        self.buffers
            .as_mut()
            .iter_mut()
            .filter_map(|buffer| buffer.pending.as_mut())
    }

    /// The last parts of all complete requests
    fn requests(&mut self) -> impl Iterator<Item = &mut PendingPart> {
        self.parts().filter(|part| part.position.is_last)
    }

    fn drop_parts(&mut self, matches: impl Fn(&PendingPart) -> bool) {
        for buffer in self.buffers.as_mut() {
            buffer.pending.take_if(|part| matches(part));
        }
    }

    fn take_first(
        &mut self,
        matches: impl Fn(&PendingPart) -> bool,
        target: &mut [u8],
    ) -> Option<Result<Request, RequestTooLong>> {
        let last = self
            .requests()
            .filter(|last| matches(last))
            .min_by_key(|last| last.position.request)?;
        let request = last.position.request;
        let len = last.position.offset + last.len;
        let target = target.get_mut(..len);
        let is_fitting = target.is_some();
        if let Some(target) = target {
            self.copy_parts(request, target);
        }
        let last = self.take_parts(request)?;
        let client = last.reply_to.client;
        Some(if is_fitting {
            Ok(Request {
                client,
                len,
                rssi: last.rssi,
                reply_to: (!last.is_left_to_others).then_some(last.reply_to),
            })
        } else {
            Err(RequestTooLong { client, len })
        })
    }

    /// Frees the buffers of all parts and returns the last one
    fn take_parts(&mut self, request: u64) -> Option<PendingPart> {
        self.buffers
            .as_mut()
            .iter_mut()
            .filter_map(|buffer| {
                buffer
                    .pending
                    .take_if(|part| part.position.request == request)
            })
            .fold(None, |last, part| {
                if part.position.is_last {
                    Some(part)
                } else {
                    last
                }
            })
    }

    fn copy_parts(&mut self, request: u64, target: &mut [u8]) {
        for buffer in self.buffers.as_mut() {
            if let Some(part) = &buffer.pending {
                if part.position.request == request {
                    let offset = part.position.offset;
                    target[offset..offset + part.len].copy_from_slice(&buffer.payload[..part.len]);
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const BUFFERS: usize = 4;

    type Pending = PendingRequests<[RequestBuffer; BUFFERS]>;

    const WHOLE: RequestPart = RequestPart {
        is_first: true,
        is_last: true,
    };
    const FIRST: RequestPart = RequestPart {
        is_first: true,
        is_last: false,
    };
    const MIDDLE: RequestPart = RequestPart {
        is_first: false,
        is_last: false,
    };
    const LAST: RequestPart = RequestPart {
        is_first: false,
        is_last: true,
    };

    fn client(id: u8) -> NonZeroU8 {
        NonZeroU8::new(id).unwrap()
    }

    /// The payload of each request is its counter
    fn push(pending: &mut Pending, client: u8, counter: u8, answer_at: u64) {
        push_part(pending, client, counter, WHOLE, answer_at);
    }

    /// Like the server does, returns the counters of the request which made room
    fn push_part(
        pending: &mut Pending,
        client: u8,
        counter: u8,
        part: RequestPart,
        answer_at: u64,
    ) -> Option<Vec<u8>> {
        let reply_to = ReplyTo {
            client: self::client(client),
            address: [client; 6],
            session: [client; 8],
            counter: counter.into(),
        };
        let position = pending.position_of(&reply_to, part)?;
        let made_room = joined(|target| pending.make_room(answer_at, position, target));
        pending.push(reply_to, position, &[counter], 0, answer_at);
        made_room
    }

    fn joined(
        take: impl FnOnce(&mut [u8]) -> Option<Result<Request, RequestTooLong>>,
    ) -> Option<Vec<u8>> {
        let mut payload = [0; BUFFERS];
        take(&mut payload).map(|request| payload[..request.unwrap().len].to_vec())
    }

    fn joined_unanswered(pending: &mut Pending) -> Option<Vec<u8>> {
        joined(|target| pending.take_unanswered(u64::MAX, target))
    }

    fn used_buffers(pending: &mut Pending) -> usize {
        pending.parts().count()
    }

    fn pending(requests: &[(u8, u8, u64)]) -> Pending {
        let mut pending = PendingRequests::new([const { RequestBuffer::new() }; BUFFERS]).unwrap();
        for &(client, counter, answer_at) in requests {
            push(&mut pending, client, counter, answer_at);
        }
        pending
    }

    /// Client, counter and whether the request has to be answered
    type Summary = Option<(u8, u8, bool)>;

    fn summary(take: impl FnOnce(&mut [u8]) -> Option<Result<Request, RequestTooLong>>) -> Summary {
        let mut payload = [0; 1];
        take(&mut payload)
            .map(Result::unwrap)
            .map(|request| (request.client.get(), payload[0], request.reply_to.is_some()))
    }

    fn unanswered(pending: &mut Pending, now: u64) -> Summary {
        summary(|target| pending.take_unanswered(now, target))
    }

    fn settled(pending: &mut Pending) -> Summary {
        summary(|target| pending.take_settled(target))
    }

    fn made_room(pending: &mut Pending, now: u64) -> Summary {
        let position = Position {
            request: u64::MAX,
            offset: 0,
            is_last: true,
        };
        summary(|target| pending.make_room(now, position, target))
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

        pending.settle(client(1), 5, 500);

        assert_eq!(settled(&mut pending), Some((1, 5, false)));
        assert_eq!(settled(&mut pending), None);
        assert_eq!(pending.next_answer_at(), Some(500));
    }

    #[test]
    fn response_settles_earlier_requests_of_the_same_client_only() {
        let mut pending = pending(&[(1, 4, 300), (2, 4, 300), (1, 5, 300), (1, 6, 300)]);

        pending.settle(client(1), 5, 300);

        assert_eq!(settled(&mut pending), Some((1, 4, false)));
        assert_eq!(settled(&mut pending), Some((1, 5, false)));
        assert_eq!(settled(&mut pending), None);
        assert_eq!(unanswered(&mut pending, 300), Some((2, 4, true)));
        assert_eq!(unanswered(&mut pending, 300), Some((1, 6, true)));
    }

    #[test]
    fn replayed_response_does_not_delay_the_answers() {
        let mut pending = pending(&[(1, 5, 300)]);

        pending.settle(client(1), 4, 500);
        pending.settle(client(2), 5, 500);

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
    fn debug_does_not_leak_the_payload() {
        let mut buffer = RequestBuffer::new();
        buffer.payload.fill(123);

        assert_eq!(
            format!("{:?}", buffer),
            "RequestBuffer { pending: None, .. }"
        );
    }

    #[test]
    fn request_not_fitting_into_the_target_is_dropped() {
        let mut pending = pending(&[(1, 5, 300), (2, 6, 300)]);

        let dropped = pending.take_unanswered(300, &mut []).unwrap().unwrap_err();

        assert_eq!((dropped.client, dropped.len), (client(1), 1));
        assert_eq!(unanswered(&mut pending, 300), Some((2, 6, true)));
        assert!(pending.is_empty());
    }

    #[test]
    fn dropped_request_makes_room() {
        let mut pending = pending(&[(1, 0, 300), (1, 1, 300), (1, 2, 300), (1, 3, 300)]);
        let position = Position {
            request: u64::MAX,
            offset: 0,
            is_last: true,
        };

        assert!(pending.make_room(300, position, &mut []).unwrap().is_err());

        assert!(pending.has_free_buffer());
    }

    #[test]
    fn parts_are_joined_even_if_the_ones_of_other_clients_are_in_between() {
        let mut pending = pending(&[]);

        push_part(&mut pending, 1, 5, FIRST, 300);
        push_part(&mut pending, 2, 8, FIRST, 300);
        assert!(pending.is_empty());
        push_part(&mut pending, 2, 9, LAST, 300);
        push_part(&mut pending, 1, 6, LAST, 300);

        assert_eq!(joined_unanswered(&mut pending), Some(vec![5, 6]));
        assert_eq!(joined_unanswered(&mut pending), Some(vec![8, 9]));
        assert_eq!(joined_unanswered(&mut pending), None);
        assert_eq!(used_buffers(&mut pending), 0);
    }

    #[test]
    fn request_with_a_missing_part_is_dropped() {
        for parts in [
            &[(6, MIDDLE), (7, LAST)][..],
            &[(5, FIRST), (7, LAST)],
            &[(7, LAST)],
            &[(5, FIRST), (6, MIDDLE), (8, FIRST), (9, LAST)],
        ] {
            let mut pending = pending(&[]);
            for (counter, part) in parts {
                push_part(&mut pending, 1, *counter, *part, 300);
            }

            let complete = parts.ends_with(&[(8, FIRST), (9, LAST)]);
            assert_eq!(
                joined_unanswered(&mut pending),
                complete.then_some(vec![8, 9])
            );
            assert_eq!(used_buffers(&mut pending), 0);
        }
    }

    #[test]
    fn whole_request_replaces_an_incomplete_one() {
        let mut pending = pending(&[]);

        push_part(&mut pending, 1, 5, FIRST, 300);
        push(&mut pending, 1, 7, 300);

        assert_eq!(used_buffers(&mut pending), 1);
        assert_eq!(joined_unanswered(&mut pending), Some(vec![7]));
    }

    #[test]
    fn later_request_does_not_replace_a_complete_one() {
        let mut pending = pending(&[]);

        push_part(&mut pending, 1, 5, FIRST, 300);
        push_part(&mut pending, 1, 6, LAST, 300);
        push(&mut pending, 1, 7, 300);

        assert_eq!(joined_unanswered(&mut pending), Some(vec![5, 6]));
        assert_eq!(joined_unanswered(&mut pending), Some(vec![7]));
    }

    #[test]
    fn response_drops_the_request_this_server_received_only_partially() {
        let mut pending = pending(&[]);
        push_part(&mut pending, 1, 5, FIRST, 300);
        push_part(&mut pending, 2, 5, FIRST, 300);

        pending.settle(client(1), 6, 300);

        assert_eq!(used_buffers(&mut pending), 1);
        push_part(&mut pending, 2, 6, LAST, 300);
        assert_eq!(joined_unanswered(&mut pending), Some(vec![5, 6]));
    }

    #[test]
    fn complete_request_makes_room_for_a_part_before_an_incomplete_one() {
        let mut pending = pending(&[]);
        push_part(&mut pending, 1, 0, FIRST, 300);
        push_part(&mut pending, 2, 0, FIRST, 300);
        push_part(&mut pending, 2, 1, LAST, 300);
        push_part(&mut pending, 3, 0, FIRST, 300);

        let made_room = push_part(&mut pending, 3, 1, LAST, 300);

        assert_eq!(made_room, Some(vec![0, 1]));
        push_part(&mut pending, 1, 1, LAST, 300);
        assert_eq!(joined_unanswered(&mut pending), Some(vec![0, 1]));
        assert_eq!(joined_unanswered(&mut pending), Some(vec![0, 1]));
        assert_eq!(used_buffers(&mut pending), 0);
    }

    #[test]
    fn oldest_incomplete_request_makes_room_for_another_part() {
        let mut pending = pending(&[]);
        for client in 1..=4 {
            push_part(&mut pending, client, client, FIRST, 300);
        }

        push_part(&mut pending, 1, 2, LAST, 300);

        assert_eq!(joined_unanswered(&mut pending), Some(vec![1, 2]));
        assert_eq!(used_buffers(&mut pending), 2);
        push_part(&mut pending, 2, 3, LAST, 300);
        assert_eq!(joined_unanswered(&mut pending), None);
    }

    #[test]
    fn request_with_more_parts_than_buffers_is_dropped() {
        let mut pending = pending(&[]);
        push_part(&mut pending, 1, 0, FIRST, 300);
        for counter in 1..=4 {
            push_part(&mut pending, 1, counter, MIDDLE, 300);
        }
        push_part(&mut pending, 1, 5, LAST, 300);

        assert_eq!(joined_unanswered(&mut pending), None);
        assert_eq!(used_buffers(&mut pending), 0);
    }

    #[test]
    fn missing_buffers_are_refused() {
        assert!(PendingRequests::new([]).is_none());
    }
}
