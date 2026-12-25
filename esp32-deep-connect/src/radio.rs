use std::{
    ffi::{c_int, c_void},
    ptr, slice,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread::sleep,
    time::{Duration, Instant},
};

use deep_connect::{MacAddress, Radio, ReceiveFilter, ReceivedFrame, MAX_FRAME_LEN};
use esp_idf_sys::{
    esp, esp_80211_tx_info_t, esp_err_t, esp_event_base_t, esp_event_handler_register,
    esp_event_handler_unregister, esp_wifi_80211_tx, esp_wifi_get_channel, esp_wifi_get_mac,
    esp_wifi_register_80211_tx_cb, esp_wifi_set_channel, esp_wifi_set_promiscuous,
    esp_wifi_set_promiscuous_filter, esp_wifi_set_promiscuous_rx_cb, esp_wifi_set_ps,
    wifi_interface_t, wifi_interface_t_WIFI_IF_STA, wifi_promiscuous_filter_t,
    wifi_promiscuous_pkt_t, wifi_promiscuous_pkt_type_t, wifi_promiscuous_pkt_type_t_WIFI_PKT_DATA,
    wifi_ps_type_t_WIFI_PS_NONE, wifi_second_chan_t_WIFI_SECOND_CHAN_NONE,
    wifi_tx_status_t_WIFI_SEND_SUCCESS, EspError, ESP_ERR_INVALID_ARG, ESP_ERR_INVALID_STATE,
    ESP_ERR_NO_MEM, ESP_EVENT_ANY_ID, WIFI_EVENT, WIFI_PROMIS_FILTER_MASK_DATA,
};
use log::warn;

const FRAME_CHECK_SEQUENCE_LEN: usize = 4;
const QUEUE_TRIES: usize = 5;
/// Set by `lmacInit` of ESP-IDF v5.5.5
const DEFAULT_TRANSMISSIONS: u8 = 32;

extern "C" {
    /// Part of libpp.a without being declared in any header of ESP-IDF
    fn esp_wifi_internal_set_retry_counter(short_frames: c_int, long_frames: c_int) -> esp_err_t;
    /// Part of libpp.a without being declared in any header of ESP-IDF
    fn ic_rx_disable_bssid_check(interface: wifi_interface_t);
}

/// The driver limits the acknowledgements to the BSSID of the access point each time the station
/// connects or scans. Only frames sent to the own MAC address are acknowledged in any case.
fn acknowledge_any_bssid() {
    unsafe { ic_rx_disable_bssid_check(wifi_interface_t_WIFI_IF_STA) };
}

unsafe extern "C" fn on_wifi_event(_: *mut c_void, _: esp_event_base_t, _: i32, _: *mut c_void) {
    acknowledge_any_bssid();
}

fn set_max_transmissions(count: u8) -> Result<(), EspError> {
    esp!(unsafe { esp_wifi_internal_set_retry_counter(count.into(), count.into()) })
}

/// Memory for a single received frame of any length, see [`EspRadio::start`]
pub struct FrameBuffer {
    data: [u8; MAX_FRAME_LEN],
    received: ReceivedFrame,
}

impl FrameBuffer {
    pub const fn new() -> Self {
        Self {
            data: [0; MAX_FRAME_LEN],
            received: ReceivedFrame { len: 0, rssi: 0 },
        }
    }
}

impl Default for FrameBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Queues the received frames without allocating memory
struct Sink {
    filter: ReceiveFilter,
    buffers: Vec<FrameBuffer>,
    oldest: usize,
    queued: usize,
}

impl Sink {
    /// The frame is lost if all buffers are in use, clients repeat it then
    fn push(&mut self, frame: &[u8], rssi: i8) {
        if self.queued == self.buffers.len() {
            return;
        }
        let index = (self.oldest + self.queued) % self.buffers.len();
        let buffer = &mut self.buffers[index];
        buffer.data[..frame.len()].copy_from_slice(frame);
        buffer.received = ReceivedFrame {
            len: frame.len(),
            rssi,
        };
        self.queued += 1;
    }

    fn pop(&mut self, target: &mut [u8]) -> Option<ReceivedFrame> {
        if self.queued == 0 {
            return None;
        }
        let FrameBuffer { data, received } = &self.buffers[self.oldest];
        let len = received.len.min(target.len());
        target[..len].copy_from_slice(&data[..len]);
        self.oldest = (self.oldest + 1) % self.buffers.len();
        self.queued -= 1;
        Some(ReceivedFrame { len, ..*received })
    }
}

/// The callback of the wifi driver has no context argument
static SINK: Mutex<Option<Sink>> = Mutex::new(None);
static FRAME_QUEUED: Condvar = Condvar::new();

fn sink() -> MutexGuard<'static, Option<Sink>> {
    SINK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How the wifi hardware finished a frame
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Transmission {
    /// Always set for a broadcast
    pub acknowledged: bool,
    /// Includes all repetitions by the hardware
    pub duration: Duration,
}

struct TransmissionLog {
    started: Option<Instant>,
    last: Option<Transmission>,
    unreported_failure: Option<Transmission>,
}

/// The callback of the wifi driver has no context argument
static TRANSMISSIONS: Mutex<TransmissionLog> = Mutex::new(TransmissionLog {
    started: None,
    last: None,
    unreported_failure: None,
});

fn transmissions() -> MutexGuard<'static, TransmissionLog> {
    TRANSMISSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The last finished frame, also available after [`EspRadio`] is dropped, because the hardware
/// might still repeat a frame at this time.
pub fn last_transmission() -> Option<Transmission> {
    transmissions().last
}

/// Sends and receives raw frames next to the regular usage of the station and access point
/// interfaces, only one instance can exist at a time.
///
/// The hardware repeats each frame which is not acknowledged by the receiver, see
/// [`EspRadio::with_max_transmissions`].
pub struct EspRadio {
    has_max_transmissions: bool,
    is_acknowledging_any_bssid: bool,
    address: MacAddress,
    start: Instant,
}

impl EspRadio {
    /// The wifi has to be started with an enabled station interface and must stay so until this is
    /// dropped.
    ///
    /// `buffers` keep the frames received between two calls of [`Radio::receive`], further ones are
    /// lost. Each repetition of a frame by the hardware needs a buffer of its own.
    pub fn start(filter: ReceiveFilter, buffers: Vec<FrameBuffer>) -> Result<Self, EspError> {
        if buffers.is_empty() {
            return Err(EspError::from_infallible::<ESP_ERR_INVALID_ARG>());
        }
        {
            let mut sink = sink();
            if sink.is_some() {
                return Err(EspError::from_infallible::<ESP_ERR_INVALID_STATE>());
            }
            *sink = Some(Sink {
                filter,
                buffers,
                oldest: 0,
                queued: 0,
            });
        }
        let mut radio = Self {
            has_max_transmissions: false,
            is_acknowledging_any_bssid: false,
            address: MacAddress::default(),
            start: Instant::now(),
        };
        let data_frames = wifi_promiscuous_filter_t {
            filter_mask: WIFI_PROMIS_FILTER_MASK_DATA,
        };
        unsafe {
            esp!(esp_wifi_get_mac(
                wifi_interface_t_WIFI_IF_STA,
                radio.address.as_mut_ptr()
            ))?;
            // frames sent while the modem sleeps would be lost
            esp!(esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE))?;
            esp!(esp_wifi_set_promiscuous_filter(&data_frames))?;
            esp!(esp_wifi_set_promiscuous_rx_cb(Some(on_frame)))?;
            esp!(esp_wifi_register_80211_tx_cb(Some(on_sent)))?;
        }
        resume_receiving()?;
        Ok(radio)
    }

    /// Limits how often a frame is sent as long as it is not acknowledged, by default up to 32
    /// times, which takes about 200 ms. Relies on a function which is not part of the API of
    /// ESP-IDF, tested with v5.5.5.
    ///
    /// Concerns the whole traffic of the wifi until this is dropped, so better do not use it next
    /// to an access point or a connected station.
    pub fn with_max_transmissions(mut self, count: u8) -> Result<Self, EspError> {
        set_max_transmissions(count)?;
        self.has_max_transmissions = true;
        Ok(self)
    }

    /// Lets the hardware acknowledge the frames sent to the station interface even if it is
    /// connected to an access point, so clients do not repeat them. A station which is not
    /// connected does that anyway.
    ///
    /// Better do not use it for a group of servers: the other ones do not get a second chance to
    /// receive an acknowledged frame.
    ///
    /// Needs the default event loop and relies on a function which is not part of the API of
    /// ESP-IDF, tested with v5.5.5.
    pub fn with_acknowledgements(mut self) -> Result<Self, EspError> {
        esp!(unsafe {
            esp_event_handler_register(
                WIFI_EVENT,
                ESP_EVENT_ANY_ID,
                Some(on_wifi_event),
                ptr::null_mut(),
            )
        })?;
        self.is_acknowledging_any_bssid = true;
        acknowledge_any_bssid();
        Ok(self)
    }
}

/// Call this after changing the mode of the wifi while an [`EspRadio`] exists, e.g. to enable the
/// access point. ESP-IDF does not specify whether the promiscuous mode survives that.
pub fn resume_receiving() -> Result<(), EspError> {
    esp!(unsafe { esp_wifi_set_promiscuous(true) })
}

impl Drop for EspRadio {
    fn drop(&mut self) {
        if let Err(e) = esp!(unsafe { esp_wifi_set_promiscuous(false) }) {
            warn!("failed to stop receiving raw frames: {}", e);
        }
        if self.has_max_transmissions {
            if let Err(e) = set_max_transmissions(DEFAULT_TRANSMISSIONS) {
                warn!("failed to restore the maximum of transmissions: {}", e);
            }
        }
        if self.is_acknowledging_any_bssid {
            unsafe {
                esp_event_handler_unregister(WIFI_EVENT, ESP_EVENT_ANY_ID, Some(on_wifi_event))
            };
        }
        unsafe { esp_wifi_set_promiscuous_rx_cb(None) };
        *sink() = None;
    }
}

impl Radio for EspRadio {
    type Error = EspError;

    fn address(&self) -> MacAddress {
        self.address
    }

    fn channel(&self) -> Result<u8, Self::Error> {
        let mut primary = 0;
        let mut second = wifi_second_chan_t_WIFI_SECOND_CHAN_NONE;
        esp!(unsafe { esp_wifi_get_channel(&mut primary, &mut second) })?;
        Ok(primary)
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), Self::Error> {
        esp!(unsafe { esp_wifi_set_channel(channel, wifi_second_chan_t_WIFI_SECOND_CHAN_NONE) })
    }

    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        const USE_SEQUENCE_NUMBER_OF_DRIVER: bool = true;

        let mut result = Ok(());
        for _ in 0..QUEUE_TRIES {
            transmissions().started = Some(Instant::now());
            result = esp!(unsafe {
                esp_wifi_80211_tx(
                    wifi_interface_t_WIFI_IF_STA,
                    frame.as_ptr().cast(),
                    frame.len() as i32,
                    USE_SEQUENCE_NUMBER_OF_DRIVER,
                )
            });
            match &result {
                Err(e) if e.code() == ESP_ERR_NO_MEM => sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        result
    }

    fn receive(
        &mut self,
        buffer: &mut [u8],
        timeout_ms: u32,
    ) -> Result<Option<ReceivedFrame>, Self::Error> {
        let failure = transmissions().unreported_failure.take();
        if let Some(failure) = failure {
            warn!("frame not acknowledged, sent for {:?}", failure.duration);
        }
        let timeout = Duration::from_millis(timeout_ms.into());
        let (mut sink, _) = FRAME_QUEUED
            .wait_timeout_while(sink(), timeout, |sink| {
                sink.as_ref().is_some_and(|sink| sink.queued == 0)
            })
            .unwrap_or_else(PoisonError::into_inner);
        Ok(sink.as_mut().and_then(|sink| sink.pop(buffer)))
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

unsafe extern "C" fn on_sent(info: *const esp_80211_tx_info_t) {
    let mut transmissions = transmissions();
    if let Some(started) = transmissions.started {
        let transmission = Transmission {
            acknowledged: (*info).tx_status == wifi_tx_status_t_WIFI_SEND_SUCCESS,
            duration: started.elapsed(),
        };
        transmissions.last = Some(transmission);
        if !transmission.acknowledged {
            transmissions.unreported_failure = Some(transmission);
        }
    }
}

/// Runs in the task of the wifi driver, so foreign frames have to be dropped as fast as possible
unsafe extern "C" fn on_frame(packet: *mut c_void, packet_type: wifi_promiscuous_pkt_type_t) {
    if packet_type != wifi_promiscuous_pkt_type_t_WIFI_PKT_DATA {
        return;
    }
    let packet = packet.cast::<wifi_promiscuous_pkt_t>();
    let control = &(*packet).rx_ctrl;
    let len = (control.sig_len() as usize).saturating_sub(FRAME_CHECK_SEQUENCE_LEN);
    let frame = slice::from_raw_parts((*packet).payload.as_ptr(), len);

    let mut sink = sink();
    let Some(sink) = sink.as_mut() else {
        return;
    };
    if sink.filter.accepts(frame) {
        sink.push(frame, control.rssi() as i8);
        FRAME_QUEUED.notify_one();
    }
}
