use std::{
    ffi::{c_int, c_void},
    ptr, slice,
    sync::{
        atomic::{AtomicU32, Ordering},
        Condvar, Mutex, MutexGuard, PoisonError,
    },
    thread::sleep,
    time::{Duration, Instant},
};

use deep_connect::{Delivery, FrameQueue, MacAddress, Radio};
use esp_idf_sys::{
    esp, esp_80211_tx_info_t, esp_err_t, esp_event_base_t, esp_event_handler_register,
    esp_event_handler_unregister, esp_wifi_80211_tx, esp_wifi_get_channel, esp_wifi_get_mac,
    esp_wifi_register_80211_tx_cb, esp_wifi_set_channel, esp_wifi_set_promiscuous,
    esp_wifi_set_promiscuous_filter, esp_wifi_set_promiscuous_rx_cb, esp_wifi_set_ps,
    wifi_interface_t, wifi_interface_t_WIFI_IF_STA, wifi_promiscuous_filter_t,
    wifi_promiscuous_pkt_t, wifi_promiscuous_pkt_type_t, wifi_promiscuous_pkt_type_t_WIFI_PKT_DATA,
    wifi_ps_type_t_WIFI_PS_NONE, wifi_second_chan_t_WIFI_SECOND_CHAN_NONE,
    wifi_tx_status_t_WIFI_SEND_SUCCESS, EspError, ESP_ERR_NO_MEM, ESP_EVENT_ANY_ID, WIFI_EVENT,
    WIFI_PROMIS_FILTER_MASK_DATA,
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

static INSTANCES: Mutex<usize> = Mutex::new(0);
static LOST_FRAMES: AtomicU32 = AtomicU32::new(0);
/// Closes the gap between checking a queue and waiting for [`FRAME_QUEUED`]
static QUEUE_CHECK: Mutex<()> = Mutex::new(());
static FRAME_QUEUED: Condvar = Condvar::new();

fn instances() -> MutexGuard<'static, usize> {
    INSTANCES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn queue_check() -> MutexGuard<'static, ()> {
    QUEUE_CHECK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn start_receiving() -> Result<(), EspError> {
    let data_frames = wifi_promiscuous_filter_t {
        filter_mask: WIFI_PROMIS_FILTER_MASK_DATA,
    };
    unsafe {
        // frames sent while the modem sleeps would be lost
        esp!(esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE))?;
        esp!(esp_wifi_set_promiscuous_filter(&data_frames))?;
        esp!(esp_wifi_set_promiscuous_rx_cb(Some(on_frame)))?;
        esp!(esp_wifi_register_80211_tx_cb(Some(on_sent)))?;
    }
    resume_receiving()
}

fn stop_receiving() {
    if let Err(e) = esp!(unsafe { esp_wifi_set_promiscuous(false) }) {
        warn!("failed to stop receiving raw frames: {}", e);
    }
    unsafe { esp_wifi_set_promiscuous_rx_cb(None) };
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
/// interfaces.
///
/// Several instances share the hardware, so a client scanning for its server also changes the channel
/// of all others. The same applies to the options, set them only for the instance living the longest.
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
    pub fn start() -> Result<Self, EspError> {
        let mut address = MacAddress::default();
        esp!(unsafe { esp_wifi_get_mac(wifi_interface_t_WIFI_IF_STA, address.as_mut_ptr()) })?;
        let mut instances = instances();
        if *instances == 0 {
            start_receiving().inspect_err(|_| stop_receiving())?;
        }
        *instances += 1;
        Ok(Self {
            has_max_transmissions: false,
            is_acknowledging_any_bssid: false,
            address,
            start: Instant::now(),
        })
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
        let mut instances = instances();
        *instances -= 1;
        if *instances == 0 {
            stop_receiving();
        }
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

    fn wait(&mut self, frames: &FrameQueue, timeout_ms: u32) -> Result<(), Self::Error> {
        let timeout = Duration::from_millis(timeout_ms.into());
        let _ = FRAME_QUEUED
            .wait_timeout_while(queue_check(), timeout, |()| frames.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        let failure = transmissions().unreported_failure.take();
        if let Some(failure) = failure {
            warn!("frame not acknowledged, sent for {:?}", failure.duration);
        }
        let lost_frames = LOST_FRAMES.swap(0, Ordering::Relaxed);
        if lost_frames > 0 {
            warn!("{} frames lost, all buffers were in use", lost_frames);
        }
        Ok(())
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

/// Runs in the task of the wifi driver, so it has to be fast
unsafe extern "C" fn on_frame(packet: *mut c_void, packet_type: wifi_promiscuous_pkt_type_t) {
    if packet_type != wifi_promiscuous_pkt_type_t_WIFI_PKT_DATA {
        return;
    }
    let packet = packet.cast::<wifi_promiscuous_pkt_t>();
    let control = &(*packet).rx_ctrl;
    let len = (control.sig_len() as usize).saturating_sub(FRAME_CHECK_SEQUENCE_LEN);
    let frame = slice::from_raw_parts((*packet).payload.as_ptr(), len);

    match deep_connect::on_frame(frame, control.rssi() as i8) {
        Delivery::Queued => {
            drop(queue_check());
            FRAME_QUEUED.notify_all();
        }
        Delivery::Lost => {
            LOST_FRAMES.fetch_add(1, Ordering::Relaxed);
        }
        Delivery::Repeated | Delivery::Unknown => {}
    }
}
