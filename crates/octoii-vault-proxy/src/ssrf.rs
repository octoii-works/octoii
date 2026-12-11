//! SSRF protection: private/reserved IPv4 & IPv6 detection (including IPv4-mapped IPv6).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::ProxyError;

/// Returns `true` if `ip` belongs to a private, loopback, link-local, CGNAT,
/// multicast, unspecified, or reserved range that must be blocked against SSRF.
pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_v4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_v6(v6),
    }
}

fn is_private_or_reserved_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918)
    if a == 10 {
        return true;
    }
    // 100.64.0.0/10 (CGNAT, RFC 6598)
    if a == 100 && (64..=127).contains(&b) {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local & cloud metadata 169.254.169.254)
    if a == 169 && b == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918)
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918)
    if a == 192 && b == 168 {
        return true;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved / broadcast)
    if a >= 224 {
        return true;
    }
    false
}

fn is_private_or_reserved_v6(v6: Ipv6Addr) -> bool {
    // Unwrap IPv4-mapped IPv6 (`::ffff:a.b.c.d`) so private IPv4 cannot bypass via v6.
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_private_or_reserved_v4(mapped_v4);
    }
    let segs = v6.segments();
    // Unwrap NAT64 well-known prefix (`64:ff9b::/96`) to prevent IPv4 SSRF bypass.
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let embedded_v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_private_or_reserved_v4(embedded_v4);
    }
    if v6.is_unspecified() || v6.is_loopback() {
        return true;
    }
    let seg0 = segs[0];
    // fc00::/7 (Unique Local Address)
    if (seg0 & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10 (Link-local)
    if (seg0 & 0xffc0) == 0xfe80 {
        return true;
    }
    // ff00::/8 (Multicast)
    if (seg0 & 0xff00) == 0xff00 {
        return true;
    }
    false
}

/// Validates resolved socket addresses against SSRF policy.
///
/// Rejects empty address lists and, unless `allow_private` is `true`, rejects the
/// entire resolution if *any* address falls in a private or reserved range.
pub fn validate_resolved_addrs(
    addrs: &[SocketAddr],
    allow_private: bool,
) -> Result<SocketAddr, ProxyError> {
    if addrs.is_empty() {
        return Err(ProxyError::EmptyResolution);
    }
    if !allow_private {
        for addr in addrs {
            if is_private_or_reserved_ip(addr.ip()) {
                return Err(ProxyError::SsrfBlocked(addr.ip().to_string()));
            }
        }
    }
    Ok(addrs[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_all_required_ipv4_private_and_reserved_ranges() {
        let blocked = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.254",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.1.2.3",
            "169.254.169.254",
            "169.254.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.255.254",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
        ];
        for s in blocked {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_private_or_reserved_ip(ip), "expected {s} to be blocked");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.1.1",
            "223.255.255.255",
        ];
        for s in allowed {
            let ip: IpAddr = s.parse().unwrap();
            assert!(
                !is_private_or_reserved_ip(ip),
                "expected {s} to be allowed"
            );
        }
    }

    #[test]
    fn blocks_ipv6_private_and_ipv4_mapped_bypass_attempts() {
        let blocked = [
            "::",
            "::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "febf::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.5",
            "::ffff:172.16.0.1",
            "::ffff:192.168.1.1",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
            "64:ff9b::169.254.169.254",
            "64:ff9b::127.0.0.1",
        ];
        for s in blocked {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_private_or_reserved_ip(ip), "expected {s} to be blocked");
        }

        let allowed = ["2606:4700:4700::1111", "2001:4860:4860::8888", "::ffff:8.8.8.8"];
        for s in allowed {
            let ip: IpAddr = s.parse().unwrap();
            assert!(
                !is_private_or_reserved_ip(ip),
                "expected {s} to be allowed"
            );
        }
    }

    #[test]
    fn validate_resolved_addrs_rejects_empty_and_mixed_private() {
        assert_eq!(
            validate_resolved_addrs(&[], false),
            Err(ProxyError::EmptyResolution)
        );

        let mixed = vec![
            "93.184.216.34:443".parse().unwrap(),
            "169.254.169.254:443".parse().unwrap(),
        ];
        assert!(matches!(
            validate_resolved_addrs(&mixed, false),
            Err(ProxyError::SsrfBlocked(_))
        ));
        assert_eq!(
            validate_resolved_addrs(&mixed, true).unwrap(),
            "93.184.216.34:443".parse::<SocketAddr>().unwrap()
        );

        let public_only = vec![
            "93.184.216.34:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert_eq!(
            validate_resolved_addrs(&public_only, false).unwrap(),
            "93.184.216.34:443".parse::<SocketAddr>().unwrap()
        );
    }
}
