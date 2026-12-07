#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when a pipe read can resolve immediately (buffered data or writer EOF).
pub fn can_resolve_read(buffered_len: usize, writer_closed: bool) -> bool {
    buffered_len > 0 || writer_closed
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::can_resolve_read;

    #[test]
    fn pipe_read_resolution_covers_all_branches() {
        assert!(can_resolve_read(4, false));
        assert!(can_resolve_read(0, true));
        assert!(!can_resolve_read(0, false));
    }
}
