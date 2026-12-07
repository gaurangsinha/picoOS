#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when the kernel has a console and is not halted.
pub fn can_boot_shell(console_ready: bool, halted: bool) -> bool {
    console_ready && !halted
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::can_boot_shell;

    #[test]
    fn boot_gate_covers_all_branches() {
        assert!(can_boot_shell(true, false));
        assert!(!can_boot_shell(true, true));
        assert!(!can_boot_shell(false, false));
    }
}
