//! Minimal RFC 1035 wildcard DNS responder for Rescue AP captive portal mode.
//!
//! Binds `<ap_ip>:53` only while in `ApRescue` and exits when the shutdown
//! watch channel flips to `true`.

use std::net::Ipv4Addr;

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

const DNS_HEADER_LEN: usize = 12;
const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;
const QCLASS_IN: u16 = 1;
const ANSWER_TTL_SECS: u32 = 30;

/// Parses a single DNS query packet and builds a wildcard response.
///
/// - `QTYPE=A`, `QCLASS=IN`: returns `NOERROR`, `AA=1`, 1 answer pointing to
///   `ap_ip` using compression pointer `0xC0 0x0C` (`TTL = 30`).
/// - `QTYPE=AAAA`, `QCLASS=IN`: returns `NOERROR`, `AA=1`, 0 answers (prevents
///   iOS/macOS IPv6 captive portal stalls).
/// - All malformed, truncated, or non-matching packets return `None`.
pub fn build_dns_response(query: &[u8], ap_ip: Ipv4Addr) -> Option<Vec<u8>> {
    if query.len() < DNS_HEADER_LEN {
        return None;
    }

    // Ignore packets that are already responses (QR bit set).
    let flags_hi = query[2];
    if (flags_hi & 0x80) != 0 {
        return None;
    }

    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount == 0 {
        return None;
    }

    // Walk QNAME labels starting at byte 12.
    let mut pos = DNS_HEADER_LEN;
    let mut total_name_len = 0usize;
    loop {
        if pos >= query.len() {
            return None;
        }
        let label_len = query[pos] as usize;
        pos += 1;
        if label_len == 0 {
            break;
        }
        // Reject compression pointers (top 2 bits set) or oversized labels in queries.
        if (label_len & 0xC0) != 0 || label_len > 63 {
            return None;
        }
        total_name_len = total_name_len.saturating_add(label_len + 1);
        if total_name_len > 255 {
            return None;
        }
        if pos + label_len > query.len() {
            return None;
        }
        pos += label_len;
    }

    // Require QTYPE (2 bytes) + QCLASS (2 bytes).
    if pos + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
    let qclass = u16::from_be_bytes([query[pos + 2], query[pos + 3]]);
    let question_end = pos + 4;

    if qclass != QCLASS_IN {
        return None;
    }

    let ancount: u16 = match qtype {
        QTYPE_A => 1,
        QTYPE_AAAA => 0,
        _ => return None,
    };

    let question = &query[DNS_HEADER_LEN..question_end];
    let extra = if ancount == 1 { 16 } else { 0 };
    let mut resp = Vec::with_capacity(DNS_HEADER_LEN + question.len() + extra);

    // Transaction ID
    resp.push(query[0]);
    resp.push(query[1]);
    // Flags: QR=1, OPCODE=0, AA=1, TC=0, preserve RD; RA=0, Z=0, RCODE=0 (NOERROR)
    resp.push(0x84 | (flags_hi & 0x01));
    resp.push(0x00);
    // QDCOUNT = 1
    resp.extend_from_slice(&1u16.to_be_bytes());
    // ANCOUNT
    resp.extend_from_slice(&ancount.to_be_bytes());
    // NSCOUNT = 0, ARCOUNT = 0
    resp.extend_from_slice(&0u16.to_be_bytes());
    resp.extend_from_slice(&0u16.to_be_bytes());
    // Question section verbatim
    resp.extend_from_slice(question);

    if ancount == 1 {
        // Name compression pointer to offset 12 (0x000C)
        resp.extend_from_slice(&[0xC0, 0x0C]);
        // TYPE = A (1)
        resp.extend_from_slice(&QTYPE_A.to_be_bytes());
        // CLASS = IN (1)
        resp.extend_from_slice(&QCLASS_IN.to_be_bytes());
        // TTL = 30s
        resp.extend_from_slice(&ANSWER_TTL_SECS.to_be_bytes());
        // RDLENGTH = 4
        resp.extend_from_slice(&4u16.to_be_bytes());
        // RDATA = ap_ip
        resp.extend_from_slice(&ap_ip.octets());
    }

    Some(resp)
}

/// Runs the captive portal wildcard DNS server until `shutdown` signals `true`.
pub async fn run_dns_server(ap_ip: Ipv4Addr, mut shutdown: watch::Receiver<bool>) {
    let bind_addr = format!("{ap_ip}:53");
    let sock = match UdpSocket::bind(&bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            warn!(addr = %bind_addr, error = %e, "failed to bind captive DNS server");
            return;
        }
    };
    info!(addr = %bind_addr, "captive DNS responder started");

    let mut buf = [0u8; 512];
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            res = sock.recv_from(&mut buf) => {
                match res {
                    Ok((n, peer)) => {
                        if let Some(reply) = build_dns_response(&buf[..n], ap_ip) {
                            if let Err(e) = sock.send_to(&reply, peer).await {
                                debug!(peer = %peer, error = %e, "captive DNS send failed");
                            }
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "captive DNS recv error");
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    info!(addr = %bind_addr, "captive DNS responder stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_query(id: [u8; 2], labels: &[&str], qtype: u16, qclass: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id);
        pkt.extend_from_slice(&[0x01, 0x00]); // RD=1
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
        pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
        for label in labels {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&qclass.to_be_bytes());
        pkt
    }

    #[test]
    fn responds_to_a_query_with_ap_ip() {
        let ap_ip = Ipv4Addr::new(192, 168, 175, 1);
        let q = make_query(
            [0xAB, 0xCD],
            &["captive", "apple", "com"],
            QTYPE_A,
            QCLASS_IN,
        );
        let resp = build_dns_response(&q, ap_ip).expect("expected DNS A response");

        // Header checks
        assert_eq!(&resp[0..2], &[0xAB, 0xCD]);
        assert_eq!(resp[2], 0x85); // QR=1, AA=1, RD=1
        assert_eq!(resp[3], 0x00); // NOERROR
        assert_eq!(u16::from_be_bytes([resp[4], resp[5]]), 1); // QDCOUNT
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1); // ANCOUNT

        // Answer section at end (16 bytes)
        let ans = &resp[resp.len() - 16..];
        assert_eq!(&ans[0..2], &[0xC0, 0x0C]); // compression pointer
        assert_eq!(&ans[2..4], &[0x00, 0x01]); // TYPE A
        assert_eq!(&ans[4..6], &[0x00, 0x01]); // CLASS IN
        assert_eq!(u32::from_be_bytes([ans[6], ans[7], ans[8], ans[9]]), 30); // TTL 30
        assert_eq!(&ans[10..12], &[0x00, 0x04]); // RDLENGTH 4
        assert_eq!(&ans[12..16], &[192, 168, 175, 1]);
    }

    #[test]
    fn responds_to_aaaa_query_with_noerror_empty() {
        let ap_ip = Ipv4Addr::new(192, 168, 175, 1);
        let q = make_query(
            [0x12, 0x34],
            &["connectivitycheck", "gstatic", "com"],
            QTYPE_AAAA,
            QCLASS_IN,
        );
        let resp = build_dns_response(&q, ap_ip).expect("expected DNS AAAA response");

        assert_eq!(&resp[0..2], &[0x12, 0x34]);
        assert_eq!(resp[2], 0x85); // QR=1, AA=1, RD=1
        assert_eq!(resp[3], 0x00); // NOERROR
        assert_eq!(u16::from_be_bytes([resp[4], resp[5]]), 1); // QDCOUNT
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 0); // ANCOUNT = 0
        assert_eq!(resp.len(), q.len());
    }

    #[test]
    fn ignores_malformed_and_truncated_packets() {
        let ap_ip = Ipv4Addr::new(192, 168, 175, 1);
        // Empty / too short
        assert!(build_dns_response(&[], ap_ip).is_none());
        assert!(build_dns_response(&[0u8; 11], ap_ip).is_none());
        // Already a response (QR=1)
        let mut qr_pkt = make_query([1, 2], &["a", "b"], QTYPE_A, QCLASS_IN);
        qr_pkt[2] |= 0x80;
        assert!(build_dns_response(&qr_pkt, ap_ip).is_none());
        // QDCOUNT = 0
        let mut qd0 = make_query([1, 2], &["a", "b"], QTYPE_A, QCLASS_IN);
        qd0[4] = 0;
        qd0[5] = 0;
        assert!(build_dns_response(&qd0, ap_ip).is_none());
        // Truncated label
        let trunc = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 10, b'a', b'b'];
        assert!(build_dns_response(&trunc, ap_ip).is_none());
        // Missing QTYPE/QCLASS
        let no_qtype = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1];
        assert!(build_dns_response(&no_qtype, ap_ip).is_none());
        // Compression pointer inside query QNAME
        let ptr = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xC0, 0x0C, 0, 1, 0, 1];
        assert!(build_dns_response(&ptr, ap_ip).is_none());
        // Wrong QCLASS (CH=3)
        let ch = make_query([1, 2], &["a"], QTYPE_A, 3);
        assert!(build_dns_response(&ch, ap_ip).is_none());
        // Unsupported QTYPE (TXT=16)
        let txt = make_query([1, 2], &["a"], 16, QCLASS_IN);
        assert!(build_dns_response(&txt, ap_ip).is_none());
    }
}
