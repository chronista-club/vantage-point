//! UDP connect はパケットを送らず、OS が宛先へ使う source address を選べる。

use std::net::{IpAddr, Ipv6Addr, UdpSocket};

fn is_advertisable_ipv6(addr: &Ipv6Addr) -> bool {
    if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
        return false;
    }
    (addr.segments()[0] & 0xe000) == 0x2000
}

pub fn local_ipv6_endpoint(port: u16) -> Option<String> {
    let probe = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    let public_v6 = Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888);
    probe.connect((public_v6, 53)).ok()?;
    let IpAddr::V6(v6) = probe.local_addr().ok()?.ip() else {
        return None;
    };
    if !is_advertisable_ipv6(&v6) {
        return None;
    }
    Some(format!("[{v6}]:{port}"))
}

pub fn local_advertised_endpoints(port: u16) -> Vec<String> {
    local_ipv6_endpoint(port).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertisable_accepts_global_unicast() {
        let gua: Ipv6Addr = "2400:4150:0:1::abcd".parse().unwrap();
        assert!(is_advertisable_ipv6(&gua));
        let gua2: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert!(is_advertisable_ipv6(&gua2));
    }

    #[test]
    fn advertisable_rejects_non_global() {
        let cases = [
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "ff02::1",
        ];
        for s in cases {
            let addr: Ipv6Addr = s.parse().unwrap();
            assert!(!is_advertisable_ipv6(&addr), "{s} は advertise 不可のはず",);
        }
    }

    #[test]
    fn local_endpoint_is_well_formed_when_present() {
        if let Some(ep) = local_ipv6_endpoint(32000) {
            let parsed: std::net::SocketAddrV6 =
                ep.parse().expect("[ipv6]:port としてパースできる");
            assert_eq!(parsed.port(), 32000);
            assert!(is_advertisable_ipv6(parsed.ip()), "GUA のみ advertise する");
        }
    }
}
