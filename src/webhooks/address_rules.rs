//! IP addresses a webhook must never reach: loopback, private, link-local (cloud metadata at
//! 169.254.169.254 included), carrier-grade NAT, multicast, reserved and unspecified ranges, IPv6
//! unique-local and site-local, and IPv4 addresses embedded in IPv6 (mapped, compatible, NAT64 and
//! 6to4), which are judged by their IPv4 part.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const IPV4: &[([u8; 4], u8, &str)] = &[
    ([0, 0, 0, 0], 8, "an unspecified address"),
    ([10, 0, 0, 0], 8, "a private address"),
    ([100, 64, 0, 0], 10, "a carrier-grade NAT address"),
    ([127, 0, 0, 0], 8, "a loopback address"),
    ([169, 254, 0, 0], 16, "a link-local address"),
    ([172, 16, 0, 0], 12, "a private address"),
    ([192, 0, 0, 0], 24, "a reserved address"),
    ([192, 0, 2, 0], 24, "a documentation address"),
    ([192, 168, 0, 0], 16, "a private address"),
    ([198, 18, 0, 0], 15, "a reserved address"),
    ([198, 51, 100, 0], 24, "a documentation address"),
    ([203, 0, 113, 0], 24, "a documentation address"),
    ([224, 0, 0, 0], 4, "a multicast address"),
    ([240, 0, 0, 0], 4, "a reserved address"),
];

const IPV6: &[(&str, u8, &str)] = &[
    ("::", 128, "an unspecified address"),
    ("::1", 128, "a loopback address"),
    ("100::", 64, "a reserved address"),
    ("64:ff9b:1::", 48, "a reserved address"),
    ("2001::", 32, "a reserved address"),
    ("2001:db8::", 32, "a documentation address"),
    ("fc00::", 7, "a unique-local address"),
    ("fe80::", 10, "a link-local address"),
    ("fec0::", 10, "a site-local address"),
    ("ff00::", 8, "a multicast address"),
];

fn contains(network: &[u8], prefix: u8, address: &[u8]) -> bool {
    let full = usize::from(prefix / 8);
    if network[..full] != address[..full] {
        return false;
    }
    let bits = prefix % 8;
    if bits == 0 {
        return true;
    }
    let mask = 0xFFu8 << (8 - bits);
    (address[full] & mask) == (network[full] & mask)
}

/// Why the address is not a public unicast address, or `None` when it may be called.
pub fn blocked_reason(address: IpAddr) -> Option<&'static str> {
    match address {
        IpAddr::V4(v4) => ipv4_reason(v4),
        IpAddr::V6(v6) => ipv6_reason(v6),
    }
}

fn ipv4_reason(address: Ipv4Addr) -> Option<&'static str> {
    if address == Ipv4Addr::BROADCAST {
        return Some("a broadcast address");
    }
    let octets = address.octets();
    IPV4.iter()
        .find(|(network, prefix, _)| contains(network, *prefix, &octets))
        .map(|(_, _, reason)| *reason)
}

fn ipv6_reason(address: Ipv6Addr) -> Option<&'static str> {
    let octets = address.octets();
    let direct = IPV6.iter().find_map(|(network, prefix, reason)| {
        let network: Ipv6Addr = network.parse().expect("built-in range");
        contains(&network.octets(), *prefix, &octets).then_some(*reason)
    });
    if direct.is_some() {
        return direct;
    }
    let embedded = |range: &str, prefix: u8| {
        let network: Ipv6Addr = range.parse().expect("built-in range");
        contains(&network.octets(), prefix, &octets)
    };
    let mapped = octets[..10].iter().all(|b| *b == 0) && octets[10] == 0xFF && octets[11] == 0xFF;
    if mapped || embedded("::", 96) || embedded("64:ff9b::", 96) {
        return ipv4_reason(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }
    if embedded("2002::", 16) {
        return ipv4_reason(Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5]));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_blocked_and_public_addresses() {
        let blocked = [
            ("127.0.0.1", "a loopback address"),
            ("127.255.255.254", "a loopback address"),
            ("10.255.255.255", "a private address"),
            ("172.31.255.255", "a private address"),
            ("192.168.1.1", "a private address"),
            ("169.254.169.254", "a link-local address"),
            ("100.127.255.255", "a carrier-grade NAT address"),
            ("0.1.2.3", "an unspecified address"),
            ("239.255.255.250", "a multicast address"),
            ("240.0.0.1", "a reserved address"),
            ("255.255.255.255", "a broadcast address"),
            ("192.0.0.8", "a reserved address"),
            ("198.18.0.1", "a reserved address"),
            ("192.0.2.10", "a documentation address"),
            ("::1", "a loopback address"),
            ("::", "an unspecified address"),
            ("fd12:3456:789a::1", "a unique-local address"),
            ("fe80::1", "a link-local address"),
            ("fec0::1", "a site-local address"),
            ("ff02::1", "a multicast address"),
            ("2001:db8::1", "a documentation address"),
            ("2001:0:4136:e378::1", "a reserved address"),
            ("::ffff:127.0.0.1", "a loopback address"),
            ("::ffff:169.254.169.254", "a link-local address"),
            ("::127.0.0.1", "a loopback address"),
            ("64:ff9b::a00:1", "a private address"),
            ("64:ff9b::7f00:1", "a loopback address"),
            ("2002:a9fe:a9fe::1", "a link-local address"),
            ("2002:c0a8:0101::1", "a private address"),
        ];
        for (address, reason) in blocked {
            assert_eq!(
                blocked_reason(address.parse().unwrap()),
                Some(reason),
                "{address}"
            );
        }
    }

    #[test]
    fn accepts_neighbours_of_blocked_ranges() {
        for address in [
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "169.253.255.255",
            "169.255.0.0",
            "11.0.0.1",
            "126.255.255.255",
            "128.0.0.1",
            "192.167.255.255",
            "192.169.0.0",
            "223.255.255.255",
            "1.1.1.1",
            "2606:4700::1111",
            "2a00:1450:4001::1",
            "fbff::1",
            "fe7f::1",
        ] {
            assert_eq!(blocked_reason(address.parse().unwrap()), None, "{address}");
        }
    }
}
