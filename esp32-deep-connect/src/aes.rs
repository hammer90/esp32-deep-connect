use deep_connect::{Block, BlockCipher, Key};
use esp_idf_sys::{esp_aes_context, esp_aes_crypt_ecb, esp_aes_setkey, ESP_AES_ENCRYPT};

/// The AES accelerator, shared with the wifi driver and mbedTLS
#[derive(Default)]
pub struct EspAes {
    context: esp_aes_context,
}

impl BlockCipher for EspAes {
    fn encrypt_block(&mut self, key: &Key, block: &mut Block) {
        let key = key.as_bytes();
        let input = *block;
        let results = unsafe {
            [
                esp_aes_setkey(&mut self.context, key.as_ptr(), 8 * key.len() as u32),
                esp_aes_crypt_ecb(
                    &mut self.context,
                    ESP_AES_ENCRYPT as i32,
                    input.as_ptr(),
                    block.as_mut_ptr(),
                ),
            ]
        };
        // sending something not encrypted would be worse than a restart
        assert_eq!(results, [0, 0], "AES accelerator failed");
    }
}
