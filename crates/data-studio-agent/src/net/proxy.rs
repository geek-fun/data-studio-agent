/// macOS network configuration (SCDynamicStore) or the Windows registry.
/// Honors NO_PROXY / the OS exception list for the target host.
pub fn system_proxy_for(host: &str, port: u16) -> Option<String> {
    use hyper_util::client::proxy::matcher::Matcher;

    let host = super::dial::unbracket(host);
    if macos_proxy_exempts(host) {
        return None;
    }
    let matcher = Matcher::from_system();
    for scheme in ["https", "http"] {
        let uri: http::Uri =
            format!("{scheme}://{}", super::dial::authority(host, port).ok()?).parse().ok()?;
        if let Some(intercept) = matcher.intercept(&uri) {
            if intercept.uri().scheme_str() == Some("http") {
                return Some(intercept.uri().to_string());
            }
        }
    }
    None
}

/// Match a host against one macOS ExceptionsList entry: exact hostname,
/// "*.suffix" wildcard, or IPv4 CIDR.
#[cfg(target_os = "macos")]
fn proxy_exempt_matches(host: &str, pattern: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let pattern = pattern.to_ascii_lowercase();
    if let Some(rest) = pattern.strip_prefix("*.") {
        return host == rest || host.ends_with(&format!(".{}", rest));
    }
    if let Some((cidr, bits)) = pattern.split_once('/') {
        let (Ok(ip), Ok(bits)) = (host.parse::<std::net::Ipv4Addr>(), bits.parse::<u8>()) else {
            return false;
        };
        if bits > 32 {
            return false;
        }
        let Some(base) = cidr.parse::<std::net::Ipv4Addr>().ok() else {
            return false;
        };
        let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
        let base_u = u32::from(base) & mask;
        return u32::from(ip) & mask == base_u;
    }
    host == pattern
}

#[cfg(target_os = "macos")]
fn macos_proxy_exempts(host: &str) -> bool {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::TCFType;
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    use system_configuration::sys::schema_definitions::kSCPropNetProxiesExceptionsList;

    let Some(store) = SCDynamicStoreBuilder::new("data-studio-agent").build() else {
        return false;
    };
    let Some(proxies) = store.get_proxies() else {
        return false;
    };
    let Some(exceptions) = proxies.find(unsafe { kSCPropNetProxiesExceptionsList }) else {
        return false;
    };
    let Some(list) = exceptions.downcast::<CFArray<*const std::ffi::c_void>>() else {
        return false;
    };
    for i in 0..list.len() {
        let item = unsafe { list.get_unchecked(i) };
        let cfstring = unsafe { CFString::wrap_under_get_rule(*item as *const _) };
        if proxy_exempt_matches(host, &cfstring.to_string()) {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn macos_proxy_exempts(_host: &str) -> bool {
    false
}
