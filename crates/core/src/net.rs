//! Pure IP and hostname helpers for SSRF address checks (no network I/O).

use std::net::IpAddr;

/// True for private, loopback, link-local, multicast, documentation, CGNAT,
/// and other non-public IPv4/IPv6 address ranges (including IPv4-mapped IPv6).
pub fn is_private_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let this_network = o[0] == 0;
            let cgnat = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
            let ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let deprecated_6to4_relay = o[..3] == [192, 88, 99];
            let benchmarking = o[0] == 198 && (o[1] & 0xfe) == 18;
            this_network
                || o[0] >= 240
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_documentation()
                || cgnat
                || ietf_protocol
                || deprecated_6to4_relay
                || benchmarking
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_special_ip(IpAddr::V4(v4));
            }
            let [a, b, c, d, e, f, _, _] = v6.segments();
            let unique_local = a & 0xfe00 == 0xfc00;
            let link_or_site_local = matches!(a & 0xffc0, 0xfe80 | 0xfec0);
            let special = matches!(
                [a, b, c, d, e, f],
                [0, 0, 0, 0, 0, 0]           // IPv4-compatible, unspecified and loopback
                    | [0, 0, 0, 0, 0xffff, 0]  // IPv4-translated
                    | [0x64, 0xff9b, 0, 0, 0, 0] // NAT64 well-known prefix
                    | [0x64, 0xff9b, 1, _, _, _] // NAT64 local-use prefix
                    | [0x100, 0, 0, 0, _, _]    // discard-only
                    | [0x2001, 0 | 0xdb8, _, _, _, _] // Teredo and documentation
                    | [0x2001, 2, 0, _, _, _]   // benchmarking (2001:2::/48)
                    | [0x2001, 0x10..=0x1f, _, _, _, _] // ORCHID (2001:10::/28)
                    | [0x2001, 0x20..=0x2f, _, _, _, _] // ORCHIDv2 (2001:20::/28)
                    | [0x2002, _, _, _, _, _] // 6to4
                    | [0x3fff, 0..=0x0fff, _, _, _, _] // documentation (3fff::/20)
            );
            v6.is_multicast() || unique_local || link_or_site_local || special
        }
    }
}

/// True when `host` is `localhost`, ends in `.localhost`, or parses as a loopback IP literal.
pub fn loopback_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.rsplit_once('.')
            .is_some_and(|(_, label)| label.eq_ignore_ascii_case("localhost"))
        || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// True when every resolved address in `ips` obeys the SSRF policy for `host`:
/// explicit loopback hosts may resolve only to loopback addresses when `allow_loopback` is true;
/// all other cases reject any private or special address.
pub fn resolved_ips_allowed(
    host: Option<&str>,
    ips: impl IntoIterator<Item = IpAddr>,
    allow_loopback: bool,
) -> bool {
    let local = allow_loopback && host.is_some_and(loopback_name);
    let mut saw_any = false;
    for ip in ips {
        saw_any = true;
        let allowed = if local {
            ip.is_loopback()
        } else {
            !is_private_or_special_ip(ip)
        };
        if !allowed {
            return false;
        }
    }
    saw_any
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn resolved_ips_policy_matches_loopback_and_public_rules() {
        let public_v4 = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));
        let loop_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let loop_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let priv_v4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        assert!(resolved_ips_allowed(
            Some("example.com"),
            [public_v4],
            false
        ));
        assert!(resolved_ips_allowed(Some("example.com"), [public_v4], true));
        assert!(!resolved_ips_allowed(
            Some("example.com"),
            [public_v4, priv_v4],
            true
        ));
        assert!(!resolved_ips_allowed(Some("example.com"), [loop_v4], true));
        assert!(!resolved_ips_allowed(Some("localhost"), [loop_v4], false));
        assert!(resolved_ips_allowed(
            Some("localhost."),
            [loop_v4, loop_v6],
            true
        ));
        assert!(!resolved_ips_allowed(
            Some("localhost"),
            [loop_v4, public_v4],
            true
        ));
        assert!(!resolved_ips_allowed(None, [loop_v4], true));
        assert!(resolved_ips_allowed(None, [public_v4], false));
        assert!(!resolved_ips_allowed(Some("example.com"), [], false));
        assert!(!resolved_ips_allowed(Some("localhost"), [], true));
        assert!(!resolved_ips_allowed(None, [], true));
    }

    #[test]
    fn special_ipv6_benchmarking_orchid_and_doc_ranges_are_blocked() {
        for special in [
            "2001:2::1",
            "2001:2:0:ffff::1",
            "2001:10::1",
            "2001:1f:ffff::1",
            "2001:20::1",
            "2001:2f:ffff::1",
            "3fff::1",
            "3fff:0fff:ffff::1",
        ] {
            let Ok(ip) = special.parse::<IpAddr>() else {
                panic!("invalid test IP: {special}");
            };
            assert!(is_private_or_special_ip(ip), "expected special: {special}");
        }
        for public in [
            "2001:2:1::1",
            "2001:f::1",
            "2001:30::1",
            "3fff:1000::1",
            "2606:4700:4700::1111",
        ] {
            let Ok(ip) = public.parse::<IpAddr>() else {
                panic!("invalid test IP: {public}");
            };
            assert!(!is_private_or_special_ip(ip), "expected public: {public}");
        }
    }
}
