#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `flag` is one of the common `-n` or `-v` tool options.
pub fn is_common_tool_flag(flag: &str) -> bool {
    flag == "-n" || flag == "-v"
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_common_tool_flag;

    #[test]
    fn tool_flag_check_covers_all_branches() {
        assert!(is_common_tool_flag("-n"));
        assert!(is_common_tool_flag("-v"));
        assert!(!is_common_tool_flag("-x"));
    }
}
