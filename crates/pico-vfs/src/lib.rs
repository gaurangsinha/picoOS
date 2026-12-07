#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `path` is non-empty and begins with `/`.
pub fn is_absolute_vfs_path(path: &str) -> bool {
    !path.is_empty() && path.starts_with('/')
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_absolute_vfs_path;

    #[test]
    fn vfs_path_check_covers_all_branches() {
        assert!(is_absolute_vfs_path("/dev/gpio/22/val"));
        assert!(!is_absolute_vfs_path("dev/gpio"));
        assert!(!is_absolute_vfs_path(""));
    }
}
