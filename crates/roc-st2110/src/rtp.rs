//! Packet parsing: Ethernet/IPv4/UDP down to RTP, and the ST 2110-20 payload
//! header (extended sequence number + sample row data headers).

/// RTP fields the receiver needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rtp<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

pub fn parse_rtp(pkt: &[u8]) -> Option<Rtp<'_>> {
    if pkt.len() < 12 || pkt[0] >> 6 != 2 {
        return None;
    }
    let padding = pkt[0] & 0x20 != 0;
    let extension = pkt[0] & 0x10 != 0;
    let cc = (pkt[0] & 0x0f) as usize;
    let mut off = 12 + 4 * cc;
    if extension {
        if pkt.len() < off + 4 {
            return None;
        }
        let words = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        off += 4 + 4 * words;
    }
    let mut end = pkt.len();
    if padding {
        let pad = *pkt.last()? as usize;
        end = end.checked_sub(pad)?;
    }
    if off > end {
        return None;
    }
    Some(Rtp {
        marker: pkt[1] & 0x80 != 0,
        payload_type: pkt[1] & 0x7f,
        seq: u16::from_be_bytes([pkt[2], pkt[3]]),
        timestamp: u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]),
        ssrc: u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]),
        payload: &pkt[off..end],
    })
}

/// One sample row data segment: `length` bytes for `row` (field `field`)
/// starting at pixel `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Srd {
    pub length: u16,
    pub field: bool,
    pub row: u16,
    pub offset: u16,
}

/// Parsed 2110-20 payload: full 32-bit sequence number, up to 3 SRDs, and
/// the sample data that follows them (SRD data back to back, in order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload<'a> {
    pub seq32: u32,
    pub srds: [Srd; 3],
    pub n_srd: usize,
    pub data: &'a [u8],
}

pub fn parse_2110_20<'a>(rtp: &Rtp<'a>) -> Option<Payload<'a>> {
    let p = rtp.payload;
    if p.len() < 2 + 6 {
        return None;
    }
    let ext = u16::from_be_bytes([p[0], p[1]]) as u32;
    let seq32 = (ext << 16) | rtp.seq as u32;
    let mut srds = [Srd { length: 0, field: false, row: 0, offset: 0 }; 3];
    let mut n = 0;
    let mut off = 2;
    loop {
        if n == 3 || p.len() < off + 6 {
            return None;
        }
        let length = u16::from_be_bytes([p[off], p[off + 1]]);
        let fr = u16::from_be_bytes([p[off + 2], p[off + 3]]);
        let co = u16::from_be_bytes([p[off + 4], p[off + 5]]);
        srds[n] = Srd { length, field: fr & 0x8000 != 0, row: fr & 0x7fff, offset: co & 0x7fff };
        n += 1;
        off += 6;
        if co & 0x8000 == 0 {
            break;
        }
    }
    Some(Payload { seq32, srds, n_srd: n, data: &p[off..] })
}

/// UDP payload of an Ethernet frame carrying IPv4/UDP (optionally one VLAN tag).
pub fn udp_payload(frame: &[u8]) -> Option<&[u8]> {
    let mut off = 12;
    let mut ethertype = u16::from_be_bytes([*frame.get(off)?, *frame.get(off + 1)?]);
    off += 2;
    if ethertype == 0x8100 {
        ethertype = u16::from_be_bytes([*frame.get(off + 2)?, *frame.get(off + 3)?]);
        off += 4;
    }
    if ethertype != 0x0800 {
        return None;
    }
    let ip = frame.get(off..)?;
    if ip.len() < 20 || ip[0] >> 4 != 4 || ip[9] != 17 {
        return None;
    }
    let ihl = (ip[0] & 0x0f) as usize * 4;
    let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ihl < 20 || total < ihl + 8 || total > ip.len() {
        return None;
    }
    let udp = &ip[ihl..total];
    let ulen = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    if ulen < 8 || ulen > udp.len() {
        return None;
    }
    Some(&udp[8..ulen])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Build a 2110-20 RTP packet (for tests).
    pub fn packet(seq32: u32, ts: u32, marker: bool, ssrc: u32, srds: &[(Srd, &[u8])]) -> Vec<u8> {
        let mut v = vec![0x80, 96 | if marker { 0x80 } else { 0 }];
        v.extend_from_slice(&(seq32 as u16).to_be_bytes());
        v.extend_from_slice(&ts.to_be_bytes());
        v.extend_from_slice(&ssrc.to_be_bytes());
        v.extend_from_slice(&((seq32 >> 16) as u16).to_be_bytes());
        for (i, (s, _)) in srds.iter().enumerate() {
            v.extend_from_slice(&s.length.to_be_bytes());
            v.extend_from_slice(&(s.row | if s.field { 0x8000 } else { 0 }).to_be_bytes());
            let cont = if i + 1 < srds.len() { 0x8000 } else { 0 };
            v.extend_from_slice(&(s.offset | cont).to_be_bytes());
        }
        for (_, d) in srds {
            v.extend_from_slice(d);
        }
        v
    }

    #[test]
    fn parses_rtp_and_srds() {
        let a = Srd { length: 4, field: false, row: 7, offset: 1916 };
        let b = Srd { length: 6, field: false, row: 8, offset: 0 };
        let pkt = packet(0x0001_fffe, 1234, true, 42, &[(a, &[1, 2, 3, 4]), (b, &[5, 6, 7, 8, 9, 10])]);
        let rtp = parse_rtp(&pkt).unwrap();
        assert!(rtp.marker);
        assert_eq!((rtp.payload_type, rtp.seq, rtp.timestamp, rtp.ssrc), (96, 0xfffe, 1234, 42));
        let p = parse_2110_20(&rtp).unwrap();
        assert_eq!(p.seq32, 0x0001_fffe);
        assert_eq!(p.n_srd, 2);
        assert_eq!(p.srds[0], a);
        assert_eq!(p.srds[1], b);
        assert_eq!(p.data, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn rejects_short_or_wrong_version() {
        assert!(parse_rtp(&[0x80; 8]).is_none());
        let mut pkt = packet(1, 1, false, 1, &[(Srd { length: 0, field: false, row: 0, offset: 0 }, &[])]);
        pkt[0] = 0x40;
        assert!(parse_rtp(&pkt).is_none());
    }

    #[test]
    fn extracts_udp_payload() {
        let mut f = vec![0u8; 12];
        f.extend_from_slice(&[0x08, 0x00]);
        let payload = [9u8, 8, 7];
        let total = 20 + 8 + payload.len();
        let mut ip = vec![0x45, 0, (total >> 8) as u8, total as u8, 0, 0, 0, 0, 64, 17, 0, 0, 192, 0, 2, 1, 239, 0, 0, 1];
        ip.extend_from_slice(&[0x13, 0x88, 0x4e, 0x20, 0, 11, 0, 0]);
        ip.extend_from_slice(&payload);
        f.extend_from_slice(&ip);
        f.extend_from_slice(&[0, 0, 0, 0]); // Ethernet padding / FCS must be ignored
        assert_eq!(udp_payload(&f), Some(&payload[..]));
    }
}
