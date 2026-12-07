#![no_std]

/// RP2040 XIP flash base address.
pub const FLASH_BASE: u32 = 0x1000_0000;

/// Total onboard QSPI flash capacity on the Raspberry Pi Pico W (2 MiB).
pub const TOTAL_FLASH_BYTES: usize = 2 * 1024 * 1024;

/// Size reserved for the RP2040 stage-2 bootloader (`boot2`).
pub const BOOT2_BYTES: usize = 256;

/// Upper bound in XIP address space for executable firmware (1 MiB, reserving top 1 MiB for `/etc`).
pub const FW_FLASH_LIMIT: u32 = FLASH_BASE + (1024 * 1024);

/// Byte offset inside QSPI flash where the persistent `/etc` `pico-flashfs` partition starts.
pub const ETC_FLASH_OFFSET: usize = 1024 * 1024;

/// Size of the persistent `/etc` `pico-flashfs` partition in bytes (1 MiB = 256 × 4 KiB sectors).
pub const ETC_FLASH_SIZE: usize = 1024 * 1024;

/// RP2040 total SRAM capacity (264 KiB).
pub const TOTAL_SRAM_BYTES: usize = 264 * 1024;

/// Phase 3 static `.data` + `.bss` SRAM ceiling (100 KiB).
pub const SRAM_BUDGET_P3_BYTES: usize = 100 * 1024;

/// RP2040 SRAM address range base.
pub const SRAM_BASE: u32 = 0x2000_0000;

/// RP2040 SRAM address range limit (264 KiB).
pub const SRAM_LIMIT: u32 = SRAM_BASE + (TOTAL_SRAM_BYTES as u32);

/// Returns the target hardware board identifier.
pub fn board_name() -> &'static str {
    "raspberry-pi-pico-w"
}
