//! Encrypted request/response messages over raw wifi frames.
//!
//! A [`Client`] sends a request to a [`Server`] without joining a network first, so a battery
//! powered station only pays for the message itself. Everything specific to the hardware is passed
//! in as [`Radio`], [`BlockCipher`] and [`Random`].
//!
//! A message has to fit into a single frame, see [`MAX_PAYLOAD_LEN`], unless it is explicitly sent
//! in parts, see [`Client::exchange_parts`] and [`Server::respond_partially`].
//!
//! See the README for the frame format and the security properties.
#![cfg_attr(not(any(test, feature = "simulation")), no_std)]
#![deny(unsafe_code)]

mod ccm;
mod client;
mod credentials;
mod frame;
mod group;
mod hal;
mod peer;
mod pending;
mod queue;
mod sequence;
mod server;
#[cfg(feature = "simulation")]
pub mod simulation;
mod state;
mod transport;

pub use client::{Client, Response};
pub use credentials::{Credentials, Key, NetworkId};
pub use frame::{MAX_FRAME_LEN, MAX_PAYLOAD_LEN};
pub use group::{GroupConfig, OtherServer, Role, MAX_ANNOUNCEMENT_LEN, MAX_SERVERS};
pub use hal::{Block, BlockCipher, MacAddress, Radio, Random};
pub use peer::Peer;
pub use pending::RequestBuffer;
pub use queue::{on_frame, Delivery, FrameBuffer, FrameQueue};
pub use server::{ReplyTo, Request, Server};
pub use state::ClientState;
pub use transport::Error;
