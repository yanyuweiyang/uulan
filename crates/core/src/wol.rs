//! Wake-on-LAN (WOL) magic packet construction and LAN broadcast sender.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

/// Parses a MAC address from `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, or `AABBCCDDEEFF`.
/// Rejects malformed strings and all-zero MACs.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let hex: String = if trimmed.contains(':') || trimmed.contains('-') {
        let parts: Vec<&str> = trimmed.split([':', '-']).collect();
        if parts.len() != 6 || parts.iter().any(|p| p.len() != 2 || !p.bytes().all(|b| b.is_ascii_hexdigit())) {
            return None;
        }
        parts.concat()
    } else if trimmed.len() == 12 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        trimmed.to_string()
    } else {
        return None;
    };
    let mut mac = [0u8; 6];
    for i in 0..6 {
        mac[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    if mac == [0u8; 6] {
        return None;
    }
    Some(mac)
}

/// Formats a 6-byte MAC address as uppercase colon-separated hex (`AA:BB:CC:DD:EE:FF`).
pub fn format_mac(mac: [u8; 6]) -> String {
    format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", mac[0], mac[1], mac[2], mac[3], mac[4], mac[5])
}

/// Builds a standard 102-byte Wake-on-LAN magic packet: 6x `0xFF` followed by 16x `mac`.
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0xFFu8; 102];
    for i in 0..16 {
        let start = 6 + i * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    pkt
}

/// Sends a WOL magic packet (3 bursts) to `255.255.255.255:9/7`, local subnet broadcast
/// addresses, and an optional explicit `broadcast` address.
pub fn send_wol(mac: [u8; 6], broadcast: Option<Ipv4Addr>) -> io::Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_broadcast(true)?;
    let pkt = magic_packet(mac);

    let mut addrs: Vec<Ipv4Addr> = crate::discovery::broadcast_targets()
        .into_iter()
        .filter(|ip| !ip.is_loopback())
        .collect();
    if let Some(ip) = broadcast.filter(|ip| !ip.is_loopback()) {
        addrs.push(ip);
    }
    if !addrs.contains(&Ipv4Addr::BROADCAST) {
        addrs.push(Ipv4Addr::BROADCAST);
    }
    addrs.sort();
    addrs.dedup();

    let mut sent_any = false;
    let mut last_err = None;
    for burst in 0..3 {
        if burst > 0 {
            std::thread::sleep(Duration::from_millis(40));
        }
        for &ip in &addrs {
            for port in [9u16, 7u16] {
                match sock.send_to(&pkt, SocketAddrV4::new(ip, port)) {
                    Ok(_) => sent_any = true,
                    Err(e) => last_err = Some(e),
                }
            }
        }
    }
    if sent_any {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::Other, "no broadcast target")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_mac() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:ff"), Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]));
        assert_eq!(parse_mac("00-11-22-33-44-55"), Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]));
        assert_eq!(parse_mac(" 001122aabbcc "), Some([0x00, 0x11, 0x22, 0xAA, 0xBB, 0xCC]));
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("aa:bb:cc:dd:ee"), None);
        assert_eq!(parse_mac("zz:bb:cc:dd:ee:ff"), None);
        assert_eq!(format_mac([0x01, 0xab, 0x23, 0xcd, 0x45, 0xef]), "01:AB:23:CD:45:EF");
    }

    #[test]
    fn magic_packet_layout() {
        let mac = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        let pkt = magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for chunk in pkt[6..].chunks_exact(6) {
            assert_eq!(chunk, &mac);
        }
    }
}
