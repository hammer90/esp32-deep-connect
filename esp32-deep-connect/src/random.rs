use deep_connect::Random;
use esp_idf_sys::esp_fill_random;

/// Only a true random source while the wifi is started
pub struct EspRandom;

impl Random for EspRandom {
    fn fill(&mut self, buffer: &mut [u8]) {
        unsafe { esp_fill_random(buffer.as_mut_ptr().cast(), buffer.len()) }
    }
}
