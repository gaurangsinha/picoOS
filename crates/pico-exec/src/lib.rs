#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `slot` fits within a non-zero task slab capacity.
pub fn is_valid_task_slot(slot: usize, capacity: usize) -> bool {
    capacity > 0 && slot < capacity
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_valid_task_slot;

    #[test]
    fn task_slot_validation_covers_all_branches() {
        assert!(is_valid_task_slot(0, 32));
        assert!(!is_valid_task_slot(32, 32));
        assert!(!is_valid_task_slot(0, 0));
    }
}
