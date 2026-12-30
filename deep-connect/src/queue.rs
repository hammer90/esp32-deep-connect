//! Hands received frames over from the thread of the wifi driver to the one polling a client or
//! server. Neither of them ever waits for the other one.

use core::{
    iter, ptr,
    sync::atomic::{AtomicBool, AtomicI8, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering},
};

use crate::{
    frame::{ReceiveFilter, UNCHANGED_BY_REPETITION},
    NetworkId, MAX_FRAME_LEN,
};

/// What happened to a frame passed to [`FrameQueue::push_if_matching`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Delivery {
    Queued,
    /// The hardware of the sender repeated a frame which is already known
    Repeated,
    /// All buffers are in use
    Lost,
    /// Belongs to somebody else
    Unknown,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct ReceivedFrame {
    pub len: usize,
    pub rssi: i8,
}

// `data` is accessed by its index, because calls of `Zip::next` are not inlined for Xtensa with
// `opt-level = "z"`, which takes about 60 instead of 7 instructions per byte.
/// Memory for a single received frame of any length, see [`FrameQueue::new`]
pub struct FrameBuffer {
    is_queued: AtomicBool,
    len: AtomicUsize,
    rssi: AtomicI8,
    data: [AtomicU8; MAX_FRAME_LEN],
}

impl FrameBuffer {
    pub const fn new() -> Self {
        Self {
            is_queued: AtomicBool::new(false),
            len: AtomicUsize::new(0),
            rssi: AtomicI8::new(0),
            data: [const { AtomicU8::new(0) }; MAX_FRAME_LEN],
        }
    }

    /// Otherwise the same frame would be a repetition
    fn forget(&self) {
        self.len.store(0, Ordering::Relaxed);
    }

    /// Also true for a frame which has been taken out of the queue already
    fn is_repeated_by(&self, frame: &[u8]) -> bool {
        self.len.load(Ordering::Relaxed) == frame.len()
            && (UNCHANGED_BY_REPETITION..frame.len())
                .all(|index| self.data[index].load(Ordering::Relaxed) == frame[index])
    }

    fn write(&self, frame: &[u8], rssi: i8) {
        for (index, byte) in frame.iter().enumerate() {
            self.data[index].store(*byte, Ordering::Relaxed);
        }
        self.len.store(frame.len(), Ordering::Relaxed);
        self.rssi.store(rssi, Ordering::Relaxed);
        self.is_queued.store(true, Ordering::Release);
    }

    fn take(&self, target: &mut [u8; MAX_FRAME_LEN]) -> Option<ReceivedFrame> {
        if !self.is_queued.load(Ordering::Acquire) {
            return None;
        }
        let received = ReceivedFrame {
            len: self.len.load(Ordering::Relaxed),
            rssi: self.rssi.load(Ordering::Relaxed),
        };
        for (index, byte) in target[..received.len].iter_mut().enumerate() {
            *byte = self.data[index].load(Ordering::Relaxed);
        }
        self.is_queued.store(false, Ordering::Release);
        Some(received)
    }
}

impl Default for FrameBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Keeps the frames received while nobody polls the client or server it belongs to
pub struct FrameQueue {
    buffers: &'static [FrameBuffer],
    /// Only used by the pushing thread
    next_push: AtomicUsize,
    /// Only used by the polling thread
    next_pop: AtomicUsize,
    is_claimed: AtomicBool,
    /// Bytes of a [`ReceiveFilter`], nothing is accepted without [`IS_ACTIVE`]
    filter: [AtomicU32; 2],
    is_registered: AtomicBool,
    next_registered: AtomicPtr<FrameQueue>,
}

const IS_ACTIVE: u8 = 1;

impl FrameQueue {
    /// Frames received while all `buffers` are in use get lost, repetitions by the hardware do not
    /// need a buffer.
    ///
    /// # Panics
    ///
    /// Without any buffer, so already at compile time for a `static`
    pub const fn new(buffers: &'static [FrameBuffer]) -> Self {
        assert!(!buffers.is_empty(), "at least one frame buffer is needed");
        Self {
            buffers,
            next_push: AtomicUsize::new(0),
            next_pop: AtomicUsize::new(0),
            is_claimed: AtomicBool::new(false),
            filter: [const { AtomicU32::new(0) }; 2],
            is_registered: AtomicBool::new(false),
            next_registered: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Only reliable in the thread polling the client or server
    pub fn is_empty(&self) -> bool {
        let index = self.next_pop.load(Ordering::Relaxed);
        !self.buffers[index].is_queued.load(Ordering::Acquire)
    }

    /// Meant for the receive callback of a wifi driver, never blocks or decrypts anything. Must not
    /// be called by several threads at the same time, frames might get lost otherwise.
    pub fn push_if_matching(&self, frame: &[u8], rssi: i8) -> Delivery {
        if !self.filter().is_some_and(|filter| filter.accepts(frame)) {
            return Delivery::Unknown;
        }
        if self
            .buffers
            .iter()
            .any(|buffer| buffer.is_repeated_by(frame))
        {
            return Delivery::Repeated;
        }
        let index = self.next_push.load(Ordering::Relaxed);
        if self.buffers[index].is_queued.load(Ordering::Acquire) {
            return Delivery::Lost;
        }
        self.push_at(index, frame, rssi);
        Delivery::Queued
    }

    fn push_at(&self, index: usize, frame: &[u8], rssi: i8) {
        self.buffers[index].write(frame, rssi);
        self.next_push
            .store((index + 1) % self.buffers.len(), Ordering::Relaxed);
    }

    fn filter(&self) -> Option<ReceiveFilter> {
        let [e, client, is_client_known, state] =
            self.filter[1].load(Ordering::Acquire).to_ne_bytes();
        let [a, b, c, d] = self.filter[0].load(Ordering::Relaxed).to_ne_bytes();
        (state == IS_ACTIVE).then_some(ReceiveFilter {
            network: NetworkId::new([a, b, c, d, e]),
            client: (is_client_known != 0).then_some(client),
        })
    }

    fn activate(&self, filter: &ReceiveFilter) {
        let [a, b, c, d, e] = *filter.network.as_bytes();
        let is_client_known = filter.client.is_some().into();
        let client = filter.client.unwrap_or_default();
        self.filter[0].store(u32::from_ne_bytes([a, b, c, d]), Ordering::Relaxed);
        self.filter[1].store(
            u32::from_ne_bytes([e, client, is_client_known, IS_ACTIVE]),
            Ordering::Release,
        );
    }

    fn deactivate(&self) {
        self.filter[1].store(0, Ordering::Release);
    }
}

/// The polling side of a [`FrameQueue`], which accepts frames as long as this exists
pub(crate) struct Inbox {
    queue: &'static FrameQueue,
}

impl Inbox {
    /// Returns `None` if the queue is already used by another client or server
    pub fn open(queue: &'static FrameQueue, filter: &ReceiveFilter) -> Option<Self> {
        if queue.is_claimed.swap(true, Ordering::Acquire) {
            return None;
        }
        let mut inbox = Self { queue };
        inbox.discard_all();
        queue.activate(filter);
        Some(inbox)
    }

    /// The driver might still be writing a frame of the previous owner, so its position must not be
    /// changed. This frame is queued afterwards.
    fn discard_all(&mut self) {
        while !self.queue.is_empty() {
            let index = self.advance();
            self.queue.buffers[index]
                .is_queued
                .store(false, Ordering::Release);
        }
        for buffer in self.queue.buffers {
            buffer.forget();
        }
    }

    /// Returns the previous position
    fn advance(&mut self) -> usize {
        let index = self.queue.next_pop.load(Ordering::Relaxed);
        self.queue
            .next_pop
            .store((index + 1) % self.queue.buffers.len(), Ordering::Relaxed);
        index
    }

    pub fn frames(&self) -> &'static FrameQueue {
        self.queue
    }

    pub fn pop(&mut self, target: &mut [u8; MAX_FRAME_LEN]) -> Option<ReceivedFrame> {
        let index = self.queue.next_pop.load(Ordering::Relaxed);
        let received = self.queue.buffers[index].take(target)?;
        self.advance();
        Some(received)
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.queue.deactivate();
        self.queue.is_claimed.store(false, Ordering::Release);
    }
}

/// Head of a linked list, because the callbacks of wifi drivers have no context argument. Queues are
/// never removed, the ones without a client or server accept nothing.
static REGISTERED: AtomicPtr<FrameQueue> = AtomicPtr::new(ptr::null_mut());

pub(crate) fn register(queue: &'static FrameQueue) {
    if queue.is_registered.swap(true, Ordering::Relaxed) {
        return;
    }
    let new_head = ptr::from_ref(queue).cast_mut();
    let mut head = REGISTERED.load(Ordering::Relaxed);
    loop {
        queue.next_registered.store(head, Ordering::Relaxed);
        match REGISTERED.compare_exchange_weak(head, new_head, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => return,
            Err(changed_head) => head = changed_head,
        }
    }
}

#[allow(unsafe_code)]
fn load_registered(queue: &AtomicPtr<FrameQueue>) -> Option<&'static FrameQueue> {
    // SAFETY: only null or a reference with static lifetime is ever stored
    unsafe { queue.load(Ordering::Acquire).as_ref() }
}

/// Passes a frame to the client or server it belongs to, see [`FrameQueue::push_if_matching`].
/// All threads blocked in [`Radio::wait`](crate::Radio::wait) have to be woken up if it is
/// [`Delivery::Queued`].
///
/// Several clients and servers can exist at the same time as long as they differ in their network,
/// see [`NetworkId::derived`]. Clients with different ids can share a network.
pub fn on_frame(frame: &[u8], rssi: i8) -> Delivery {
    iter::successors(load_registered(&REGISTERED), |queue| {
        load_registered(&queue.next_registered)
    })
    .map(|queue| queue.push_if_matching(frame, rssi))
    .find(|delivery| *delivery != Delivery::Unknown)
    .unwrap_or(Delivery::Unknown)
}

#[cfg(test)]
mod test {
    use std::thread;

    use super::*;
    use crate::frame::example_frame;

    const BUFFERS: usize = 3;
    const RSSI: i8 = -50;
    const NETWORK: NetworkId = NetworkId::new([2, 1, 2, 3, 4]);

    fn queue() -> &'static FrameQueue {
        let buffers = Box::leak(Box::new([const { FrameBuffer::new() }; BUFFERS]));
        Box::leak(Box::new(FrameQueue::new(buffers)))
    }

    fn open(queue: &'static FrameQueue) -> Inbox {
        open_for(queue, None)
    }

    fn open_for(queue: &'static FrameQueue, client: Option<u8>) -> Inbox {
        let filter = ReceiveFilter {
            network: NETWORK,
            client,
        };
        Inbox::open(queue, &filter).unwrap()
    }

    fn frame(counter: u32) -> Vec<u8> {
        example_frame(NETWORK, 7, counter)
    }

    fn repetition_of(frame: &[u8]) -> Vec<u8> {
        let mut repetition = frame.to_vec();
        repetition[1] |= 0x08;
        repetition[2] ^= 0xff;
        repetition
    }

    fn push(queue: &FrameQueue, frame: &[u8]) -> Delivery {
        queue.push_if_matching(frame, RSSI)
    }

    fn pop(inbox: &mut Inbox) -> Option<Vec<u8>> {
        let mut target = [0; MAX_FRAME_LEN];
        inbox.pop(&mut target).map(|received| {
            assert_eq!(received.rssi, RSSI);
            target[..received.len].to_vec()
        })
    }

    #[test]
    fn order_is_kept_if_buffers_are_used_again() {
        let queue = queue();
        let mut inbox = open(queue);

        for counter in 0..10 {
            assert_eq!(push(queue, &frame(2 * counter)), Delivery::Queued);
            assert_eq!(push(queue, &frame(2 * counter + 1)), Delivery::Queued);
            assert_eq!(pop(&mut inbox), Some(frame(2 * counter)));
            assert_eq!(pop(&mut inbox), Some(frame(2 * counter + 1)));
            assert_eq!(pop(&mut inbox), None);
        }
    }

    #[test]
    fn repetitions_of_several_clients_need_no_buffer() {
        let queue = queue();
        let mut inbox = open(queue);
        let frames = [frame(1), frame(2)];
        for frame in &frames {
            assert_eq!(push(queue, frame), Delivery::Queued);
        }

        for _ in 0..32 {
            for frame in &frames {
                assert_eq!(push(queue, &repetition_of(frame)), Delivery::Repeated);
            }
        }

        assert_eq!(pop(&mut inbox), Some(frame(1)));
        assert_eq!(push(queue, &repetition_of(&frame(1))), Delivery::Repeated);
        assert_eq!(pop(&mut inbox), Some(frame(2)));
        assert_eq!(pop(&mut inbox), None);
    }

    /// Otherwise somebody else could suppress a frame by guessing its counter
    #[test]
    fn forged_frame_does_not_replace_the_authentic_one() {
        let queue = queue();
        let mut inbox = open(queue);
        let mut forged = frame(1);
        *forged.last_mut().unwrap() ^= 1;

        assert_eq!(push(queue, &forged), Delivery::Queued);
        assert_eq!(push(queue, &frame(1)), Delivery::Queued);

        assert_eq!(pop(&mut inbox), Some(forged));
        assert_eq!(pop(&mut inbox), Some(frame(1)));
    }

    #[test]
    fn lost_frame_is_accepted_if_it_is_repeated_later() {
        let queue = queue();
        let mut inbox = open(queue);
        for counter in 0..BUFFERS as u32 {
            assert_eq!(push(queue, &frame(counter)), Delivery::Queued);
        }
        let late = frame(BUFFERS as u32);
        assert_eq!(push(queue, &late), Delivery::Lost);

        assert_eq!(pop(&mut inbox), Some(frame(0)));

        assert_eq!(push(queue, &repetition_of(&late)), Delivery::Queued);
    }

    #[test]
    fn frames_of_others_are_unknown() {
        let queue = queue();
        let mut inbox = open_for(queue, Some(7));
        let foreign_network = NetworkId::new([2, 1, 2, 3, 5]);

        assert_eq!(
            push(queue, &example_frame(NETWORK, 8, 1)),
            Delivery::Unknown
        );
        assert_eq!(
            push(queue, &example_frame(foreign_network, 7, 1)),
            Delivery::Unknown
        );
        assert_eq!(push(queue, &[]), Delivery::Unknown);
        assert_eq!(pop(&mut inbox), None);

        assert_eq!(push(queue, &frame(1)), Delivery::Queued);
    }

    #[test]
    fn frames_are_only_accepted_while_somebody_is_interested() {
        let queue = queue();
        assert_eq!(push(queue, &frame(1)), Delivery::Unknown);
        let inbox = open(queue);
        assert_eq!(push(queue, &frame(1)), Delivery::Queued);
        drop(inbox);
        assert_eq!(push(queue, &frame(2)), Delivery::Unknown);

        let mut inbox = open(queue);

        assert_eq!(pop(&mut inbox), None);
        assert_eq!(push(queue, &frame(1)), Delivery::Queued);
        assert_eq!(pop(&mut inbox), Some(frame(1)));
    }

    #[test]
    fn frame_finished_after_a_reopening_does_not_block_later_ones() {
        let queue = queue();
        let mut inbox = open(queue);
        assert_eq!(push(queue, &frame(1)), Delivery::Queued);
        assert_eq!(pop(&mut inbox), Some(frame(1)));
        let index_known_by_driver = queue.next_push.load(Ordering::Relaxed);

        drop(inbox);
        let mut inbox = open(queue);
        queue.push_at(index_known_by_driver, &frame(2), RSSI);

        assert_eq!(pop(&mut inbox), Some(frame(2)));
        for counter in 3..3 + 2 * BUFFERS as u32 {
            assert_eq!(push(queue, &frame(counter)), Delivery::Queued);
            assert_eq!(pop(&mut inbox), Some(frame(counter)));
        }
    }

    #[test]
    fn is_empty_until_a_frame_is_queued() {
        let queue = queue();
        let mut inbox = open(queue);
        assert!(queue.is_empty());

        for counter in 0..2 * BUFFERS as u32 {
            assert_eq!(push(queue, &frame(counter)), Delivery::Queued);
            assert!(!queue.is_empty());
            assert_eq!(pop(&mut inbox), Some(frame(counter)));
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn queue_is_not_shared() {
        let queue = queue();
        let filter = ReceiveFilter {
            network: NETWORK,
            client: None,
        };
        let mut inbox = open(queue);

        assert!(Inbox::open(queue, &filter).is_none());

        assert_eq!(push(queue, &frame(1)), Delivery::Queued);
        assert_eq!(pop(&mut inbox), Some(frame(1)));
        drop(inbox);
        assert!(Inbox::open(queue, &filter).is_some());
    }

    #[test]
    fn frames_survive_the_change_of_the_thread() {
        const FRAMES: u32 = 5_000;

        let queue = queue();
        let mut inbox = open(queue);
        let driver = thread::spawn(move || {
            for counter in 0..FRAMES {
                let frame = frame(counter);
                while push(queue, &frame) == Delivery::Lost {
                    thread::yield_now();
                }
            }
        });

        for counter in 0..FRAMES {
            let received = loop {
                match pop(&mut inbox) {
                    Some(received) => break received,
                    None => thread::yield_now(),
                }
            };
            assert_eq!(received, frame(counter));
        }

        driver.join().unwrap();
        assert_eq!(pop(&mut inbox), None);
    }
}
