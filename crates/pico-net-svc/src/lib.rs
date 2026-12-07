#![no_std]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

/// Returns true when `port` matches one of picoOS's v1 service ports (`23` Telnet, `80` HTTP).
pub fn is_supported_service_port(port: u16) -> bool {
    port == 23 || port == 80
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::is_supported_service_port;

    #[test]
    fn service_port_check_covers_all_branches() {
        assert!(is_supported_service_port(23));
        assert!(is_supported_service_port(80));
        assert!(!is_supported_service_port(22));
    }
}
