use hyper_util::client::proxy::matcher::Matcher;
use zeroize::Zeroizing;

pub(crate) struct SystemProxy {
    pub uri: String,
    pub basic_auth: Option<Zeroizing<String>>,
}

/// macOS network configuration (SCDynamicStore) or the Windows registry.
/// Honors NO_PROXY / the OS exception list for the target host.
/// Returns the redacted proxy URI without embedded credentials.
pub fn system_proxy_for(host: &str, port: u16) -> Option<String> {
    resolve_system_proxy(host, port).map(|proxy| proxy.uri)
}

/// Resolve the system HTTP proxy along with any Basic Proxy-Authorization
/// header that hyper-util stripped out of `intercept.uri()`.
pub(crate) fn resolve_system_proxy(host: &str, port: u16) -> Option<SystemProxy> {
    let host = super::dial::unbracket(host);
    if macos_proxy_exempts(host) {
        return None;
    }
    let matcher = Matcher::from_system();
    match_system_proxy(&matcher, host, port)
}

fn match_system_proxy(matcher: &Matcher, host: &str, port: u16) -> Option<SystemProxy> {
    let authority = super::dial::authority(host, port).ok()?;
    for scheme in ["https", "http"] {
        let uri: http::Uri = format!("{scheme}://{authority}").parse().ok()?;
        if let Some(intercept) = matcher.intercept(&uri) {
            if intercept.uri().scheme_str() == Some("http") {
                let basic_auth = intercept
                    .basic_auth()
                    .and_then(|value| value.to_str().ok())
                    .map(|value| Zeroizing::new(value.to_owned()));
                return Some(SystemProxy { uri: intercept.uri().to_string(), basic_auth });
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
    use system_configuration::core_foundation::base::{CFType, TCFType};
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
        let Some(item) = list.get(i) else {
            continue;
        };
        if item.is_null() {
            continue;
        }
        // Validate the element type before reading as CFString.
        let value = unsafe { CFType::wrap_under_get_rule(*item) };
        let Some(cfstring) = value.downcast::<CFString>() else {
            continue;
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_system_proxy_preserves_basic_auth_and_redacts_uri() {
        let matcher = Matcher::builder().all("http://alice%40corp:s3cr3t@proxy.corp:8080").build();
        let resolved =
            match_system_proxy(&matcher, "bastion.example.test", 22).expect("matched http proxy");
        assert_eq!(resolved.uri, "http://proxy.corp:8080/");
        assert!(!resolved.uri.contains("s3cr3t"));
        assert_eq!(
            resolved.basic_auth.as_deref().map(String::as_str),
            Some("Basic YWxpY2VAY29ycDpzM2NyM3Q=")
        );
    }

    #[test]
    fn match_system_proxy_skips_non_http_schemes() {
        let matcher = Matcher::builder().all("socks5://proxy.corp:1080").build();
        assert!(match_system_proxy(&matcher, "bastion.example.test", 22).is_none());
    }
}
