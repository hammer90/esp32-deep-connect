#![allow(dead_code)]

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use deep_connect::{
    simulation::{frame_queue, Air, AirFrame, SimulatedRadio, SoftwareAes, TestRandom, RSSI},
    Client, ClientState, Credentials, Key, MacAddress, NetworkId, Peer, RequestBuffer, Role,
    Server, MAX_PAYLOAD_LEN,
};

pub const NETWORK: NetworkId = NetworkId::from_name("test");
pub const KEY: Key = Key::new([1; 32]);
pub const CLIENT: MacAddress = [2, 0, 0, 0, 0, 1];
pub const TIMEOUT_MS: u32 = 300;
pub const DWELL_MS: u32 = 30;
pub const FRAME_BUFFERS: usize = 32;
pub const MAX_REQUEST_LEN: usize = 3 * MAX_PAYLOAD_LEN;

pub type TestClient<'s> = Client<'s, SimulatedRadio, SoftwareAes, TestRandom>;
pub type TestServer =
    Server<SimulatedRadio, SoftwareAes, TestRandom, Vec<Peer>, Vec<RequestBuffer>>;

pub fn request_buffers(count: usize) -> Vec<RequestBuffer> {
    (0..count).map(|_| RequestBuffer::new()).collect()
}

/// Answers each request with the same bytes in reverse order, limited to a single frame
pub struct EchoServer {
    stop: Arc<AtomicBool>,
    is_primary: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    handle: Option<JoinHandle<()>>,
}

impl EchoServer {
    pub fn spawn(server: TestServer) -> Self {
        Self::spawn_with(server, true, Duration::ZERO)
    }

    /// Needs some time for each request before it is answered
    pub fn spawn_slow(server: TestServer, processing_time: Duration) -> Self {
        Self::spawn_with(server, true, processing_time)
    }

    /// Receives requests, but never answers them
    pub fn spawn_mute(server: TestServer) -> Self {
        Self::spawn_with(server, false, Duration::ZERO)
    }

    fn spawn_with(mut server: TestServer, answers: bool, processing_time: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let is_primary = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(vec![]));
        let (is_stopped, role, received) = (stop.clone(), is_primary.clone(), requests.clone());
        let handle = thread::spawn(move || {
            let mut buffer = [0; MAX_REQUEST_LEN];
            while !is_stopped.load(Ordering::Relaxed) {
                let request = server.receive(&mut buffer, 5).unwrap();
                role.store(server.role() == Role::Primary, Ordering::Relaxed);
                let Some(request) = request else {
                    continue;
                };
                assert_eq!(request.rssi, RSSI);
                let mut data = buffer[..request.len].to_vec();
                received.lock().unwrap().push(data.clone());
                thread::sleep(processing_time);
                if let Some(reply_to) = request.reply_to.filter(|_| answers) {
                    data.reverse();
                    data.truncate(MAX_PAYLOAD_LEN);
                    server.respond(reply_to, &data).unwrap();
                }
            }
        });
        Self {
            stop,
            is_primary,
            requests,
            handle: Some(handle),
        }
    }

    pub fn is_primary(&self) -> bool {
        self.is_primary.load(Ordering::Relaxed)
    }

    pub fn requests(&self) -> Vec<Vec<u8>> {
        self.requests.lock().unwrap().clone()
    }

    pub fn stop(mut self) -> Vec<Vec<u8>> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().unwrap().join().unwrap();
        self.requests()
    }
}

/// Otherwise the threads of failed tests would go on
impl Drop for EchoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn wake_up<'s>(air: &Air, state: &'s ClientState) -> TestClient<'s> {
    wake_up_as(7, CLIENT, air, state)
}

pub fn wake_up_as<'s>(
    client: u8,
    address: MacAddress,
    air: &Air,
    state: &'s ClientState,
) -> TestClient<'s> {
    let credentials = Credentials {
        network: NETWORK,
        client,
        key: KEY,
    };
    Client::new(
        air.radio(address, 1),
        SoftwareAes,
        TestRandom,
        credentials,
        state,
        frame_queue(FRAME_BUFFERS),
    )
}

pub fn receive(client: &mut TestClient, request: &[u8]) -> Option<Vec<u8>> {
    receive_within(client, &[request], TIMEOUT_MS)
}

pub fn receive_within(
    client: &mut TestClient,
    parts: &[&[u8]],
    timeout_ms: u32,
) -> Option<Vec<u8>> {
    let mut buffer = [0; MAX_PAYLOAD_LEN];
    client
        .receive_for_parts(parts, &mut buffer, timeout_ms)
        .unwrap()
        .map(|response| {
            assert_eq!(response.rssi, RSSI);
            buffer[..response.len].to_vec()
        })
}

pub fn sent_by(frames: &[AirFrame], sender: MacAddress) -> Vec<AirFrame> {
    frames
        .iter()
        .filter(|frame| frame.sender == sender)
        .cloned()
        .collect()
}
