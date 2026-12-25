use crate::Key;

pub type MacAddress = [u8; 6];
pub type Block = [u8; 16];

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct ReceivedFrame {
    pub len: usize,
    pub rssi: i8,
}

/// Sends and receives raw 802.11 frames, from the frame control field up to but without the FCS.
pub trait Radio {
    type Error;

    fn address(&self) -> MacAddress;

    fn channel(&self) -> Result<u8, Self::Error>;

    fn set_channel(&mut self, channel: u8) -> Result<(), Self::Error>;

    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error>;

    /// Returns `None` if there was no frame within the timeout. With a timeout of 0 only an already
    /// received frame is returned. Frames refused by a [`ReceiveFilter`](crate::ReceiveFilter) may be dropped.
    ///
    /// All other frames received between two calls have to be queued by the implementation: several
    /// clients may send at the same time while the application is still busy with a request, and
    /// nobody else listens then.
    fn receive(
        &mut self,
        buffer: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<ReceivedFrame>, Self::Error>;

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
