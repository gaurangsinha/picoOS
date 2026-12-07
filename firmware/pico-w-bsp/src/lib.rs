#![no_std]

/// Returns the target hardware board identifier.
pub fn board_name() -> &'static str {
    "raspberry-pi-pico-w"
}
