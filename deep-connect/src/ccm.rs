//! AES-CCM (RFC 3610) with the parameters of WPA2: a 13 byte nonce and an 8 byte tag.

use crate::{Block, BlockCipher, Key};

pub const NONCE_LEN: usize = 13;
pub const TAG_LEN: usize = 8;

const BLOCK_LEN: usize = 16;
const LENGTH_FIELD_LEN: usize = BLOCK_LEN - 1 - NONCE_LEN;
const LENGTH_FLAGS: u8 = LENGTH_FIELD_LEN as u8 - 1;
const TAG_FLAGS: u8 = ((TAG_LEN as u8 - 2) / 2) << 3;
const ASSOCIATED_DATA_FLAG: u8 = 0x40;

pub type Nonce = [u8; NONCE_LEN];
pub type Tag = [u8; TAG_LEN];

/// `associated_data` must not be empty and shorter than 0xff00 bytes
pub fn seal(
    cipher: &mut impl BlockCipher,
    key: &Key,
    nonce: &Nonce,
    associated_data: &[u8],
    message: &mut [u8],
) -> Tag {
    let mac = cbc_mac(cipher, key, nonce, associated_data, message);
    apply_key_stream(cipher, key, nonce, message);
    encrypt_tag(cipher, key, nonce, &mac)
}

/// The content of `message` must not be used if this returns false
#[must_use]
pub fn open(
    cipher: &mut impl BlockCipher,
    key: &Key,
    nonce: &Nonce,
    associated_data: &[u8],
    message: &mut [u8],
    tag: &[u8],
) -> bool {
    apply_key_stream(cipher, key, nonce, message);
    let mac = cbc_mac(cipher, key, nonce, associated_data, message);
    equal_in_constant_time(&encrypt_tag(cipher, key, nonce, &mac), tag)
}

fn equal_in_constant_time(left: &[u8], right: &[u8]) -> bool {
    let difference = left
        .iter()
        .zip(right)
        .fold(0, |difference, (left, right)| difference | (left ^ right));
    left.len() == right.len() && core::hint::black_box(difference) == 0
}

fn cbc_mac(
    cipher: &mut impl BlockCipher,
    key: &Key,
    nonce: &Nonce,
    associated_data: &[u8],
    message: &[u8],
) -> Block {
    let mut mac = block_with_nonce(
        ASSOCIATED_DATA_FLAG | TAG_FLAGS | LENGTH_FLAGS,
        nonce,
        message.len() as u16,
    );
    cipher.encrypt_block(key, &mut mac);

    let associated_len = (associated_data.len() as u16).to_be_bytes();
    let (first, remaining) =
        associated_data.split_at(associated_data.len().min(BLOCK_LEN - associated_len.len()));
    xor(&mut mac, &associated_len);
    xor(&mut mac[associated_len.len()..], first);
    cipher.encrypt_block(key, &mut mac);

    for chunk in remaining.chunks(BLOCK_LEN).chain(message.chunks(BLOCK_LEN)) {
        xor(&mut mac, chunk);
        cipher.encrypt_block(key, &mut mac);
    }
    mac
}

fn apply_key_stream(cipher: &mut impl BlockCipher, key: &Key, nonce: &Nonce, message: &mut [u8]) {
    for (counter, chunk) in (1..).zip(message.chunks_mut(BLOCK_LEN)) {
        let mut key_stream = block_with_nonce(LENGTH_FLAGS, nonce, counter);
        cipher.encrypt_block(key, &mut key_stream);
        xor(chunk, &key_stream);
    }
}

fn encrypt_tag(cipher: &mut impl BlockCipher, key: &Key, nonce: &Nonce, mac: &Block) -> Tag {
    let mut tag = [0; TAG_LEN];
    tag.copy_from_slice(&mac[..TAG_LEN]);
    let mut key_stream = block_with_nonce(LENGTH_FLAGS, nonce, 0);
    cipher.encrypt_block(key, &mut key_stream);
    xor(&mut tag, &key_stream);
    tag
}

fn block_with_nonce(flags: u8, nonce: &Nonce, trailer: u16) -> Block {
    let mut block = [0; BLOCK_LEN];
    block[0] = flags;
    block[1..=NONCE_LEN].copy_from_slice(nonce);
    block[NONCE_LEN + 1..].copy_from_slice(&trailer.to_be_bytes());
    block
}

/// Limited to the shorter one of both slices
fn xor(target: &mut [u8], source: &[u8]) {
    // `Zip::next` is not inlined for Xtensa with `opt-level = "z"`
    (0..target.len().min(source.len())).for_each(|index| target[index] ^= source[index]);
}

#[cfg(test)]
mod test {
    use ::ccm::{
        aead::{generic_array::GenericArray, AeadInPlace, KeyInit},
        consts::{U13, U8},
        Ccm,
    };
    use aes::Aes256;

    use super::*;
    use crate::simulation::SoftwareAes;

    const KEY: Key = Key::new([0x5a; Key::LEN]);
    const NONCE: Nonce = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index * 7) as u8).collect()
    }

    #[test]
    fn seal_matches_reference_implementation() {
        let reference = Ccm::<Aes256, U8, U13>::new(GenericArray::from_slice(KEY.as_bytes()));
        for associated_len in [1, 13, 14, 15, 26, 30, 31, 64] {
            for message_len in [0, 1, 15, 16, 17, 32, 100, 1448] {
                let associated_data = bytes(associated_len);
                let mut expected = bytes(message_len);
                let expected_tag = reference
                    .encrypt_in_place_detached(
                        GenericArray::from_slice(&NONCE),
                        &associated_data,
                        &mut expected,
                    )
                    .unwrap();

                let mut message = bytes(message_len);
                let tag = seal(
                    &mut SoftwareAes,
                    &KEY,
                    &NONCE,
                    &associated_data,
                    &mut message,
                );

                assert_eq!(message, expected);
                assert_eq!(tag.as_slice(), expected_tag.as_slice());
            }
        }
    }

    #[test]
    fn open_restores_the_message() {
        let mut message = bytes(100);
        let tag = seal(&mut SoftwareAes, &KEY, &NONCE, &[1], &mut message);

        assert!(open(
            &mut SoftwareAes,
            &KEY,
            &NONCE,
            &[1],
            &mut message,
            &tag
        ));
        assert_eq!(message, bytes(100));
    }

    #[test]
    fn open_refuses_every_modification() {
        let mut sealed = bytes(40);
        let tag = seal(&mut SoftwareAes, &KEY, &NONCE, &[1, 2], &mut sealed);
        let is_accepted =
            |key: &Key, nonce: &Nonce, associated_data: &[u8], message: &[u8], tag: &[u8]| {
                open(
                    &mut SoftwareAes,
                    key,
                    nonce,
                    associated_data,
                    &mut message.to_vec(),
                    tag,
                )
            };
        assert!(is_accepted(&KEY, &NONCE, &[1, 2], &sealed, &tag));

        assert!(!is_accepted(
            &Key::new([0; 32]),
            &NONCE,
            &[1, 2],
            &sealed,
            &tag
        ));
        assert!(!is_accepted(&KEY, &[0; 13], &[1, 2], &sealed, &tag));
        assert!(!is_accepted(&KEY, &NONCE, &[1, 3], &sealed, &tag));
        assert!(!is_accepted(&KEY, &NONCE, &[1, 2], &sealed[1..], &tag));
        assert!(!is_accepted(&KEY, &NONCE, &[1, 2], &sealed, &tag[1..]));
        for index in 0..sealed.len() {
            let mut modified = sealed.clone();
            modified[index] ^= 1;
            assert!(!is_accepted(&KEY, &NONCE, &[1, 2], &modified, &tag));
        }
        for index in 0..tag.len() {
            let mut modified = tag;
            modified[index] ^= 0x80;
            assert!(!is_accepted(&KEY, &NONCE, &[1, 2], &sealed, &modified));
        }
    }
}
