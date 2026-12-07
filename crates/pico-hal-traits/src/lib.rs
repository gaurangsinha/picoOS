#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `pin` is within `0..=max_pin` and not reserved for internal CYW43 control (`23`).
pub fn is_valid_user_gpio(pin: u8, max_pin: u8) -> bool {
    pin <= max_pin && pin != 23
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_valid_user_gpio;

    #[test]
    fn gpio_validation_covers_all_branches() {
        assert!(is_valid_user_gpio(22, 28));
        assert!(!is_valid_user_gpio(23, 28));
        assert!(!is_valid_user_gpio(29, 28));
    }
}
