//! Pure-`std` IEEE 802.3 CRC-32 checksum implementation.
//!
//! Uses the standard reflected polynomial `0xEDB8_8320` (same as gzip, zlib,
//! PNG, and Ethernet) with a compile-time 256-entry lookup table.

/// Compile-time IEEE 802.3 CRC-32 lookup table.
const TABLE: [u32; 256] = make_table();

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Streaming IEEE 802.3 CRC-32 hasher.
#[derive(Debug, Clone)]
pub(crate) struct Crc32 {
    state: u32,
}

impl Crc32 {
    /// Creates a new hasher in its initial state.
    pub(crate) const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Feeds `bytes` into the running checksum.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        let mut crc = self.state;
        for &byte in bytes {
            let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
            crc = (crc >> 8) ^ TABLE[idx];
        }
        self.state = crc;
    }

    /// Finalizes and returns the 32-bit CRC checksum.
    pub(crate) const fn finalize(self) -> u32 {
        !self.state
    }
}

/// Computes the IEEE 802.3 CRC-32 checksum of `bytes` in one shot.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(bytes);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_standard_ieee_test_vector() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        let mut streaming = Crc32::new();
        streaming.update(b"1234");
        streaming.update(b"567");
        streaming.update(b"89");
        assert_eq!(streaming.finalize(), 0xCBF4_3926);
    }
}
