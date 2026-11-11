/// 96-bit STM32 unique device ID. The base address `0x1FFF7A10` is stable across STM32
/// families, so this works on any STM32 without a HAL dependency.
pub fn uid() -> [u8; 12] {
    const UID_ADDR: *const u32 = 0x1FFF_7A10 as *const u32;
    let words = unsafe {
        [
            core::ptr::read_volatile(UID_ADDR),
            core::ptr::read_volatile(UID_ADDR.wrapping_add(1)),
            core::ptr::read_volatile(UID_ADDR.wrapping_add(2)),
        ]
    };
    let mut bytes = [0u8; 12];
    for (i, w) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    bytes
}

/// A locally-administered unicast MAC derived from the UID (billy5 convention: bytes 6..12).
pub fn uid_mac() -> [u8; 6] {
    let u = uid();
    let mut mac = [u[6], u[7], u[8], u[9], u[10], u[11]];
    mac[0] |= 0x02; // locally administered
    mac[0] &= !0x01; // unicast
    mac
}

/// A deterministic per-chip seed for the network stack (these chips have no RNG).
pub fn uid_seed() -> u64 {
    let u = uid();
    u64::from_le_bytes(u[0..8].try_into().unwrap())
}
