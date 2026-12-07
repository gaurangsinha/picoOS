#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `offset` aligns cleanly to a non-zero flash page size.
pub fn is_page_aligned(offset: usize, page_size: usize) -> bool {
    page_size > 0 && offset.is_multiple_of(page_size)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_page_aligned;

    #[test]
    fn page_alignment_covers_all_branches() {
        assert!(is_page_aligned(512, 256));
        assert!(!is_page_aligned(300, 256));
        assert!(!is_page_aligned(0, 0));
    }
}
