//! Pure RFC 1035 captive-portal DNS responder (no external dependencies, host-testable).

/// Build a DNS reply pointing any `A` (`1`) or `ANY` (`255`) query to `ap_ip`,
/// while returning `ANCOUNT = 0` (NODATA) for `AAAA` (`28`), `HTTPS` (`65`), and
/// other record types so phones immediately use the IPv4 `A` answer.
pub fn build_captive_dns_reply(query: &[u8], ap_ip: [u8; 4]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    // Reject packets that are already responses (QR=1) or have QDCOUNT == 0.
    if (query[2] & 0x80) != 0 || (query[4] == 0 && query[5] == 0) {
        return None;
    }

    let mut pos = 12usize;
    while pos < query.len() {
        let len = query[pos] as usize;
        if len == 0 {
            pos += 1;
            break;
        }
        if (len & 0xC0) != 0 || pos + 1 + len >= query.len() {
            return None;
        }
        pos += 1 + len;
    }
    if pos + 4 > query.len() {
        return None;
    }
    let q_end = pos + 4;
    let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
    let want_a = qtype == 1 || qtype == 255;

    let mut resp = Vec::with_capacity(q_end + if want_a { 16 } else { 0 });
    // Header: ID, flags (QR=1, AA=1, RD=1, RA=1), QDCOUNT=1, ANCOUNT=1|0, NS=0, AR=0
    resp.extend_from_slice(&query[0..2]);
    resp.extend_from_slice(&[0x85, 0x80]);
    resp.extend_from_slice(&[0x00, 0x01]);
    resp.extend_from_slice(&[0x00, if want_a { 0x01 } else { 0x00 }]);
    resp.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    // Echo the single Question verbatim (stripping any trailing EDNS OPT records)
    resp.extend_from_slice(&query[12..q_end]);

    if want_a {
        resp.extend_from_slice(&[
            0xC0, 0x0C, // Name pointer to offset 12
            0x00, 0x01, // TYPE = A
            0x00, 0x01, // CLASS = IN
            0x00, 0x00, 0x00, 0x3C, // TTL = 60s
            0x00, 0x04, // RDLENGTH = 4
            ap_ip[0], ap_ip[1], ap_ip[2], ap_ip[3],
        ]);
    }

    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_query(qtype: u16) -> Vec<u8> {
        let mut q = vec![
            0x12, 0x34, // ID
            0x01, 0x00, // Standard query, RD=1
            0x00, 0x01, // QDCOUNT=1
            0x00, 0x00, // ANCOUNT=0
            0x00, 0x00, // NSCOUNT=0
            0x00, 0x00, // ARCOUNT=0
        ];
        // "captive.apple.com"
        for label in [b"captive".as_slice(), b"apple".as_slice(), b"com".as_slice()] {
            q.push(label.len() as u8);
            q.extend_from_slice(label);
        }
        q.push(0x00);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&[0x00, 0x01]); // QCLASS IN
        q
    }

    #[test]
    fn captive_dns_a_query_returns_ap_ip() {
        let mut q = sample_query(1);
        // Add trailing EDNS0 OPT bytes to verify ARCOUNT=0 stripping
        q.extend_from_slice(&[0x00, 0x00, 0x29, 0x05, 0xB4, 0x00, 0x00, 0x00, 0x00]);
        let r = build_captive_dns_reply(&q, [192, 168, 71, 1]).expect("valid A reply");
        assert_eq!(&r[0..4], &[0x12, 0x34, 0x85, 0x80]);
        assert_eq!(&r[4..8], &[0x00, 0x01, 0x00, 0x01]); // QD=1, AN=1
        assert_eq!(&r[8..12], &[0x00, 0x00, 0x00, 0x00]); // NS=0, AR=0
        assert_eq!(&r[r.len() - 4..], &[192, 168, 71, 1]);
    }

    #[test]
    fn captive_dns_aaaa_and_https_return_nodata() {
        for qtype in [28u16, 65u16] {
            let q = sample_query(qtype);
            let r = build_captive_dns_reply(&q, [192, 168, 71, 1]).expect("valid NODATA reply");
            assert_eq!(&r[6..8], &[0x00, 0x00]); // ANCOUNT=0
            assert_eq!(r.len(), q.len());
        }
    }
}
