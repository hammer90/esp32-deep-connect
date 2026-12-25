//! In-memory replacement of the hardware for tests

use std::{
    convert::Infallible,
    hash::{BuildHasher, Hasher, RandomState},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use aes::{
    cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit},
    Aes256,
};

use crate::{
    frame::SEQUENCE_CONTROL, Block, BlockCipher, Delivery, FrameBuffer, FrameQueue, Key,
    MacAddress, Radio, Random,
};

pub const RSSI: i8 = -42;

const RETRY_FLAG: u8 = 0x08;

/// Lives as long as the process, which is fine for tests only
pub fn frame_queue(buffers: usize) -> &'static FrameQueue {
    let buffers: Vec<_> = (0..buffers).map(|_| FrameBuffer::new()).collect();
    Box::leak(Box::new(FrameQueue::new(buffers.leak())))
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct AirFrame {
    pub channel: u8,
    pub sender: MacAddress,
    pub data: Vec<u8>,
}

struct Station {
    address: MacAddress,
    channel: u8,
    frames: Option<&'static FrameQueue>,
    is_frame_queued: bool,
}

#[derive(Default)]
struct AirState {
    stations: Vec<Station>,
    log: Vec<AirFrame>,
    frames_to_lose: usize,
    repetitions: usize,
    injected: u16,
}

/// The medium shared by all [`SimulatedRadio`]s
#[derive(Clone)]
pub struct Air {
    inner: Arc<(Mutex<AirState>, Condvar)>,
    speed: u32,
}

impl Default for Air {
    fn default() -> Self {
        Self::accelerated(1)
    }
}

impl Air {
    /// The time of all radios passes `speed` times faster
    pub fn accelerated(speed: u32) -> Self {
        Self {
            inner: Default::default(),
            speed,
        }
    }

    pub fn radio(&self, address: MacAddress, channel: u8) -> SimulatedRadio {
        let mut state = self.state();
        state.stations.push(Station {
            address,
            channel,
            frames: None,
            is_frame_queued: false,
        });
        SimulatedRadio {
            station: state.stations.len() - 1,
            address,
            air: self.clone(),
            start: Instant::now(),
        }
    }

    /// Everything sent so far, including lost frames
    pub fn log(&self) -> Vec<AirFrame> {
        self.state().log.clone()
    }

    pub fn lose_next_frames(&self, count: usize) {
        self.state().frames_to_lose = count;
    }

    /// Like the hardware does if a frame is not acknowledged
    pub fn repeat_each_frame(&self, repetitions: usize) {
        self.state().repetitions = repetitions;
    }

    pub fn move_station(&self, address: MacAddress, channel: u8) {
        for station in &mut self.state().stations {
            if station.address == address {
                station.channel = channel;
            }
        }
    }

    /// Like an attacker with a radio of its own, not part of the log. Its hardware uses its own
    /// sequence numbers, so this is not mistaken for a repetition of a recorded frame.
    pub fn inject(&self, channel: u8, data: &[u8]) {
        let mut state = self.state();
        state.injected = state.injected.wrapping_add(1);
        let mut data = data.to_vec();
        data[SEQUENCE_CONTROL].copy_from_slice(&state.injected.to_le_bytes());
        self.deliver(&mut state, channel, None, &data);
    }

    fn state(&self) -> MutexGuard<'_, AirState> {
        self.inner.0.lock().unwrap()
    }

    fn send(&self, sender: usize, data: &[u8]) {
        let mut state = self.state();
        let Station {
            channel, address, ..
        } = state.stations[sender];
        state.log.push(AirFrame {
            channel,
            sender: address,
            data: data.to_vec(),
        });
        if state.frames_to_lose > 0 {
            state.frames_to_lose -= 1;
            return;
        }
        self.deliver(&mut state, channel, Some(sender), data);
        let mut repetition = data.to_vec();
        repetition[1] |= RETRY_FLAG;
        for _ in 0..state.repetitions {
            self.deliver(&mut state, channel, Some(sender), &repetition);
        }
    }

    fn deliver(&self, state: &mut AirState, channel: u8, sender: Option<usize>, data: &[u8]) {
        for (index, station) in state.stations.iter_mut().enumerate() {
            let Some(frames) = station.frames else {
                continue;
            };
            if station.channel == channel && Some(index) != sender {
                station.is_frame_queued |= frames.push_if_matching(data, RSSI) == Delivery::Queued;
            }
        }
        self.inner.1.notify_all();
    }
}

pub struct SimulatedRadio {
    station: usize,
    address: MacAddress,
    air: Air,
    start: Instant,
}

impl Radio for SimulatedRadio {
    type Error = Infallible;

    fn address(&self) -> MacAddress {
        self.address
    }

    fn channel(&self) -> Result<u8, Self::Error> {
        Ok(self.air.state().stations[self.station].channel)
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), Self::Error> {
        self.air.state().stations[self.station].channel = channel;
        Ok(())
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        self.air.send(self.station, frame);
        Ok(())
    }

    fn deliver_to(&mut self, frames: &'static FrameQueue) {
        self.air.state().stations[self.station].frames = Some(frames);
    }

    fn wait(&mut self, timeout_ms: u32) -> Result<(), Self::Error> {
        let (mut state, _) = self
            .air
            .inner
            .1
            .wait_timeout_while(
                self.air.state(),
                Duration::from_millis(timeout_ms.into()) / self.air.speed,
                |state| !state.stations[self.station].is_frame_queued,
            )
            .unwrap();
        state.stations[self.station].is_frame_queued = false;
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        (self.start.elapsed() * self.air.speed).as_millis() as u64
    }
}

pub struct SoftwareAes;

impl BlockCipher for SoftwareAes {
    fn encrypt_block(&mut self, key: &Key, block: &mut Block) {
        Aes256::new(GenericArray::from_slice(key.as_bytes()))
            .encrypt_block(GenericArray::from_mut_slice(block));
    }
}

/// Differs on each call, but is not suited for anything besides tests
pub struct TestRandom;

impl Random for TestRandom {
    fn fill(&mut self, buffer: &mut [u8]) {
        for chunk in buffer.chunks_mut(8) {
            let random = RandomState::new().build_hasher().finish().to_ne_bytes();
            chunk.copy_from_slice(&random[..chunk.len()]);
        }
    }
}
