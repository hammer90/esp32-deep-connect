//! The hardware of the ESP32 for [`deep_connect`], based on ESP-IDF.

mod aes;
mod radio;
mod random;

pub use aes::EspAes;
pub use radio::{last_transmission, resume_receiving, EspRadio, FrameBuffer, Transmission};
pub use random::EspRandom;

pub type EspClient<'s> = deep_connect::Client<'s, EspRadio, EspAes, EspRandom>;
pub type EspServer = deep_connect::Server<
    EspRadio,
    EspAes,
    EspRandom,
    Vec<deep_connect::Peer>,
    Vec<deep_connect::RequestBuffer>,
>;
