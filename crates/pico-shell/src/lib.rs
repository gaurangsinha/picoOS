#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `byte` is ASCII horizontal shell whitespace.
pub fn is_shell_whitespace(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_shell_whitespace;

    #[test]
    fn shell_whitespace_covers_all_branches() {
        assert!(is_shell_whitespace(b' '));
        assert!(is_shell_whitespace(b'\t'));
        assert!(!is_shell_whitespace(b'|'));
    }
}
