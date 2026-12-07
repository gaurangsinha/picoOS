const CRC32_POLY_REFLECTED: u32 = 0xEDB8_8320;

/// Returns the initial seed for an IEEE 802.3 CRC32 accumulator.
pub fn crc32_init() -> u32 {
    0xFFFF_FFFF
}

/// Folds `data` into a running IEEE 802.3 CRC32 accumulator.
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        let mut bit = 0u8;
        while bit < 8 {
            let lsb = (crc & 1) != 0;
            crc >>= 1;
            if lsb {
                crc ^= CRC32_POLY_REFLECTED;
            }
            bit += 1;
        }
    }
    crc
}

/// Finalizes an IEEE 802.3 CRC32 accumulator.
pub fn crc32_finalize(crc: u32) -> u32 {
    !crc
}

/// Computes the IEEE 802.3 CRC32 checksum of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    crc32_finalize(crc32_update(crc32_init(), data))
}
