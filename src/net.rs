// SPDX-FileCopyrightText: 2026 Harmony contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What this machine knows about its own address.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// The address of the default route if the internet can reach it directly. Behind NAT there is
/// none: only somebody outside could tell. No packet is sent.
pub fn public_ip() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_public(ip) => Some(ip),
        _ => None,
    }
}

pub fn is_public(ip: Ipv4Addr) -> bool {
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || is_cgnat(ip))
}

/// 100.64.0.0/10: the provider shares one public address between customers.
pub fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// The interface whose network `subnet` (a /24) overlaps with, if this machine has one.
pub fn clash(subnet: &str) -> Option<String> {
    overlap(&std::fs::read_to_string("/proc/net/route").ok()?, subnet)
}

/// `routes` is `/proc/net/route`: addresses are hexadecimal, last part first.
fn overlap(routes: &str, subnet: &str) -> Option<String> {
    let subnet = u32::from(subnet.strip_suffix("/24")?.parse::<Ipv4Addr>().ok()?);
    let number = |s: &str| u32::from_str_radix(s, 16).ok().map(u32::swap_bytes);
    routes.lines().skip(1).find_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let (to, mask) = (number(fields.get(1)?)?, number(fields.get(7)?)?);
        // Not the default route.
        let common = mask & 0xffff_ff00;
        (mask != 0 && to & common == subnet & common).then(|| fields[0].to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clashes() {
        let routes = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
            eth0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\n\
            eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n\
            wg0\t0000640A\t00000000\t0001\t0\t0\t0\t0000FFFF\n\
            tun0\t0506070A\t00000000\t0001\t0\t0\t0\tFFFFFFFF\n";
        let clash = |s| overlap(routes, s);
        assert_eq!(clash("10.213.77.0/24"), None);
        assert_eq!(clash("192.168.1.0/24").as_deref(), Some("eth0"));
        assert_eq!(clash("10.100.7.0/24").as_deref(), Some("wg0"));
        assert_eq!(clash("10.7.6.0/24").as_deref(), Some("tun0"));
    }

    #[test]
    fn public_or_not() {
        for ip in [
            "10.1.2.3",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.9.9",
            "127.0.0.1",
            "169.254.1.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["9.9.9.9", "100.63.0.1", "100.128.0.1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
