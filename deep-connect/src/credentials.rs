use core::fmt;

/// Static AES-256 key of one client
#[derive(PartialEq, Eq, Clone)]
pub struct Key([u8; 32]);

impl Key {
    pub const LEN: usize = 32;

    pub const fn new(key: [u8; Self::LEN]) -> Self {
        Self(key)
    }

    /// Parses 64 hex digits, usable at compile time
    pub const fn from_hex(hex: &str) -> Option<Self> {
        let hex = hex.as_bytes();
        if hex.len() != 2 * Self::LEN {
            return None;
        }
        let mut key = [0; Self::LEN];
        let mut index = 0;
        while index < Self::LEN {
            key[index] = match (hex_digit(hex[2 * index]), hex_digit(hex[2 * index + 1])) {
                (Some(high), Some(low)) => high << 4 | low,
                _ => return None,
            };
            index += 1;
        }
        Some(Self(key))
    }

    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

const fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Shared by a server and its clients, the first 5 bytes of the BSSID of all their frames
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct NetworkId([u8; 5]);

impl NetworkId {
    const LOCALLY_ADMINISTERED: u8 = 0b10;
    const MULTICAST: u8 = 0b01;

    /// The address type bits of the first byte are overwritten, so it never matches the BSSID of
    /// a real access point.
    pub const fn new(mut id: [u8; 5]) -> Self {
        id[0] = (id[0] | Self::LOCALLY_ADMINISTERED) & !Self::MULTICAST;
        Self(id)
    }

    /// Derives the id from a name both sides already know, e.g. an SSID
    pub const fn from_name(name: &str) -> Self {
        const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;

        let name = name.as_bytes();
        let mut hash = FNV_OFFSET_BASIS;
        let mut index = 0;
        while index < name.len() {
            hash = (hash ^ name[index] as u64).wrapping_mul(FNV_PRIME);
            index += 1;
        }
        let [a, b, c, d, e, ..] = hash.to_le_bytes();
        Self::new([a, b, c, d, e])
    }

    pub const fn as_bytes(&self) -> &[u8; 5] {
        &self.0
    }
}

/// What a client needs to know to reach its servers
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Credentials {
    pub network: NetworkId,
    /// Unique per network, tells the server which key belongs to a frame
    pub client: u8,
    pub key: Key,
}

#[cfg(test)]
mod key {
    use super::*;

    const HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191A1B1C1D1E1F";

    #[test]
    fn from_hex() {
        let key = Key::from_hex(HEX).unwrap();

        assert_eq!(key, Key::new(core::array::from_fn(|index| index as u8)));
    }

    #[test]
    fn from_hex_with_wrong_length() {
        assert_eq!(Key::from_hex(&HEX[2..]), None);
        assert_eq!(Key::from_hex(""), None);
    }

    #[test]
    fn from_hex_with_invalid_digit() {
        assert_eq!(Key::from_hex(&HEX.replace('f', "g")), None);
    }

    #[test]
    fn debug_does_not_leak_the_key() {
        assert_eq!(format!("{:?}", Key::new([42; 32])), "Key(..)");
    }
}

#[cfg(test)]
mod network_id {
    use super::*;

    #[test]
    fn is_a_locally_administered_unicast_address() {
        assert_eq!(NetworkId::new([0xff; 5]).as_bytes()[0], 0xfe);
        assert_eq!(NetworkId::new([0; 5]).as_bytes()[0], 0x02);
    }

    #[test]
    fn from_name_depends_on_name() {
        assert_eq!(NetworkId::from_name("a"), NetworkId::from_name("a"));
        assert_ne!(NetworkId::from_name("a"), NetworkId::from_name("b"));
    }
}
