use crate::{
    queue::{self, FrameQueue},
    Key,
};

pub type MacAddress = [u8; 6];
pub type Block = [u8; 16];

/// Sends and receives raw 802.11 frames, from the frame control field up to but without the FCS.
pub trait Radio {
    type Error;

    fn address(&self) -> MacAddress;

    fn channel(&self) -> Result<u8, Self::Error>;

    fn set_channel(&mut self, channel: u8) -> Result<(), Self::Error>;

    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error>;

    /// Called once by each new client or server. All frames received from now on have to be passed to
    /// [`FrameQueue::push_if_matching`].
    ///
    /// By default the queue replaces the one used by [`on_frame`](crate::on_frame), so nothing is
    /// left to do for a driver with a global callback.
    fn deliver_to(&mut self, frames: &'static FrameQueue) {
        queue::register(frames);
    }

    /// Blocks until a frame is [queued](crate::Delivery::Queued) or the timeout is over. Has to
    /// return immediately if one was queued since the last call, returning too early does no harm.
    fn wait(&mut self, timeout_ms: u32) -> Result<(), Self::Error>;

    /// Monotonic clock
    fn now_ms(&self) -> u64;
}

/// AES-256 encryption of a single block, decryption is never needed.
pub trait BlockCipher {
    fn encrypt_block(&mut self, key: &Key, block: &mut Block);
}

/// The nonces depend on it, so it has to be a cryptographically secure source.
pub trait Random {
    fn fill(&mut self, buffer: &mut [u8]);
}
